"""Verify scripts/local-gate.sh scoping and fail-closed fallbacks without invoking Nix/Cargo."""

import os
from pathlib import Path
import shlex
import shutil
import stat
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("local-gate.sh")
REPO_ROOT = SCRIPT.parent.parent

ORDER_UP_VARS = (
    "ORDER_UP_TIER",
    "ORDER_UP_PACKAGES",
    "ORDER_UP_CARGO_P_ARGS",
    "ORDER_UP_NEXTEST_FILTER",
    "ORDER_UP_CHANGED_FILES",
    "ORDER_UP_CRAP_SCOPE",
    "ORDER_UP_SCOPE_JSON",
    "LOCAL_GATE_DRY_RUN",
)

FULL_CLIPPY = [
    "cargo",
    "clippy",
    "--locked",
    "--workspace",
    "--all-targets",
    "--",
    "-D",
    "warnings",
    "-A",
    "clippy::double_must_use",
]
FULL_PROPTEST = [
    "env",
    "PROPTEST_CASES=256",
    "cargo",
    "test",
    "--locked",
    "--workspace",
    "--test",
    "properties",
]
FULL_NEXTEST = ["cargo", "nextest", "run", "--workspace", "--locked", "--no-tests=fail"]
FULL_DOCTEST = ["cargo", "test", "--workspace", "--locked", "--doc"]
UI_UNIT = ["bash", "-lc", "cd e2e && node --test --test-concurrency=2 unit/*.test.cjs"]
GATE_TESTS = ["python3", "-m", "unittest", "discover", "-s", "scripts", "-p", "test_local_gate.py", "-v"]


class LocalGateScopingTest(unittest.TestCase):
    def run_gate(self, *args, env_overrides=None, in_nix_shell=True):
        env = {k: v for k, v in os.environ.items() if k not in ORDER_UP_VARS}
        if in_nix_shell:
            env["IN_NIX_SHELL"] = "impure"
        else:
            env.pop("IN_NIX_SHELL", None)
        if env_overrides:
            env.update(env_overrides)
        proc = subprocess.run(
            ["bash", str(SCRIPT), "--dry-run", *args],
            cwd=REPO_ROOT,
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(
            proc.returncode,
            0,
            f"local-gate.sh failed (rc={proc.returncode})\nstdout:\n{proc.stdout}\nstderr:\n{proc.stderr}",
        )
        cmds = [
            shlex.split(line.removeprefix("[dry-run] "))
            for line in proc.stdout.splitlines()
            if line.startswith("[dry-run] ")
        ]
        return proc.stdout, proc.stderr, cmds

    def test_standalone_runs_full_workspace_omnibus(self):
        _, _, cmds = self.run_gate()
        self.assertEqual(
            cmds,
            [
                ["cargo", "fmt", "--all", "--check"],
                ["nix", "flake", "check", "--no-build", "--no-update-lock-file"],
                [
                    "nix",
                    "develop",
                    ".#fuzz",
                    "--no-update-lock-file",
                    "--command",
                    "bash",
                    "scripts/fuzz/fuzz.sh",
                    "check",
                ],
                FULL_CLIPPY,
                FULL_PROPTEST,
                FULL_NEXTEST,
                FULL_DOCTEST,
                UI_UNIT,
                GATE_TESTS,
            ],
        )

    def test_full_and_scheduled_tiers_ignore_scoped_vars(self):
        for tier in ("full", "scheduled", "pre-release", "extended"):
            with self.subTest(tier=tier):
                _, _, cmds = self.run_gate(
                    env_overrides={
                        "ORDER_UP_TIER": tier,
                        "ORDER_UP_PACKAGES": "coordinator-synth",
                        "ORDER_UP_CARGO_P_ARGS": "-p coordinator-synth",
                        "ORDER_UP_NEXTEST_FILTER": "test(api::routes::pages::)",
                        "ORDER_UP_CHANGED_FILES": "docs/RECOVERY.md",
                    }
                )
                self.assertIn(FULL_CLIPPY, cmds)
                self.assertIn(FULL_PROPTEST, cmds)
                self.assertIn(FULL_NEXTEST, cmds)
                self.assertIn(FULL_DOCTEST, cmds)
                self.assertIn(["nix", "flake", "check", "--no-build", "--no-update-lock-file"], cmds)
                self.assertIn(UI_UNIT, cmds)
                self.assertIn(GATE_TESTS, cmds)

    def test_leaf_synth_scopes_to_package_and_skips_irrelevant_phases(self):
        stdout, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator-synth",
                "ORDER_UP_CARGO_P_ARGS": "-p coordinator-synth",
                "ORDER_UP_CHANGED_FILES": "crates/synth/src/bin/synth.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                ["cargo", "fmt", "--all", "--check"],
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "coordinator-synth",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                    "-A",
                    "clippy::double_must_use",
                ],
                ["cargo", "nextest", "run", "--locked", "-p", "coordinator-synth", "--no-tests=fail"],
                ["cargo", "test", "--locked", "-p", "coordinator-synth", "--doc"],
            ],
        )
        self.assertIn("proptest: skipping (no matching changed files)", stdout)

    def test_binary_only_enclave_skips_doctests_proptest_and_allows_zero_unit_tests(self):
        stdout, _, cmds = self.run_gate(
            "--factory-phase",
            "tests",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator-verifier-enclave",
                "ORDER_UP_CARGO_P_ARGS": "-p coordinator-verifier-enclave",
            },
        )
        self.assertEqual(
            cmds, [["cargo", "nextest", "run", "--locked", "-p", "coordinator-verifier-enclave"]]
        )
        self.assertIn("doctests: skipping (no scoped packages define src/lib.rs", stdout)

        stdout_p, _, cmds_p = self.run_gate(
            "--factory-phase",
            "proptest",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator-verifier-enclave",
            },
        )
        self.assertEqual(cmds_p, [])
        self.assertIn("proptest: skipping (no scoped packages define tests/properties.rs", stdout_p)

    def test_mixed_packages_filters_proptest_to_packages_with_properties_target(self):
        _, _, cmds = self.run_gate(
            "--factory-phase",
            "proptest",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator coordinator-synth coordinator-ark-swap",
            },
        )
        self.assertEqual(
            cmds,
            [
                [
                    "env",
                    "PROPTEST_CASES=256",
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-ark-swap",
                    "--test",
                    "properties",
                ],
            ],
        )

    def test_virtual_ui_scope_applies_nextest_filter_with_no_tests_fail(self):
        ui_filter = "test(api::routes::pages::) or test(api::ui_files::)"
        stdout, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator",
                "ORDER_UP_CARGO_P_ARGS": "-p coordinator",
                "ORDER_UP_NEXTEST_FILTER": ui_filter,
                "ORDER_UP_CHANGED_FILES": "crates/coordinator/src/api/routes/pages/public.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                ["cargo", "fmt", "--all", "--check"],
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "coordinator",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                    "-A",
                    "clippy::double_must_use",
                ],
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "coordinator",
                    "--no-tests=fail",
                    "-E",
                    ui_filter,
                ],
            ],
        )
        self.assertIn("doctests: skipping under narrowed nextest filter", stdout)

    def test_templates_crate_scopes_to_templates_and_coordinator_with_ui_unit(self):
        stdout, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator coordinator-templates",
                "ORDER_UP_CARGO_P_ARGS": "-p coordinator -p coordinator-templates",
                "ORDER_UP_CHANGED_FILES": "crates/coordinator-templates/src/pages/help/mod.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                ["cargo", "fmt", "--all", "--check"],
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-templates",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                    "-A",
                    "clippy::double_must_use",
                ],
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-templates",
                    "--no-tests=fail",
                ],
                [
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-templates",
                    "--doc",
                ],
                UI_UNIT,
            ],
        )
        self.assertIn("fuzz: skipping (no matching changed files)", stdout)
        self.assertIn("proptest: skipping (no matching changed files)", stdout)

    def test_mixed_coordinator_and_synth_retains_synth_doctests_under_filter(self):
        mixed_filter = (
            "package(coordinator-synth) or (package(coordinator) and (test(api::routes::pages::)))"
        )
        _, _, cmds = self.run_gate(
            "--factory-phase",
            "tests",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator coordinator-synth",
                "ORDER_UP_NEXTEST_FILTER": mixed_filter,
            },
        )
        self.assertEqual(
            cmds,
            [
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-synth",
                    "--no-tests=fail",
                    "-E",
                    mixed_filter,
                ],
                ["cargo", "test", "--locked", "-p", "coordinator-synth", "--doc"],
            ],
        )

    def test_ui_assets_crate_scopes_to_assets_and_coordinator_with_ui_unit(self):
        stdout, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator coordinator-ui-assets",
                "ORDER_UP_CARGO_P_ARGS": "-p coordinator -p coordinator-ui-assets",
                "ORDER_UP_CHANGED_FILES": "crates/coordinator-ui-assets/build.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                ["cargo", "fmt", "--all", "--check"],
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-ui-assets",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                    "-A",
                    "clippy::double_must_use",
                ],
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-ui-assets",
                    "--no-tests=fail",
                ],
                [
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-ui-assets",
                    "--doc",
                ],
                UI_UNIT,
            ],
        )
        self.assertIn("fuzz: skipping (no matching changed files)", stdout)
        self.assertIn("proptest: skipping (no matching changed files)", stdout)

    def test_cli_crate_scopes_to_coordinator_cli_and_skips_irrelevant_phases(self):
        stdout, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator-cli",
                "ORDER_UP_CARGO_P_ARGS": "-p coordinator-cli",
                "ORDER_UP_CHANGED_FILES": "crates/coordinator-cli/src/admin_cli.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                ["cargo", "fmt", "--all", "--check"],
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "coordinator-cli",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                    "-A",
                    "clippy::double_must_use",
                ],
                ["cargo", "nextest", "run", "--locked", "-p", "coordinator-cli", "--no-tests=fail"],
                ["cargo", "test", "--locked", "-p", "coordinator-cli", "--doc"],
            ],
        )
        self.assertIn("fuzz: skipping (no matching changed files)", stdout)
        self.assertIn("proptest: skipping (no matching changed files)", stdout)
        self.assertIn("ui-unit: skipping (no matching changed files)", stdout)

    def test_config_crate_scopes_with_fuzz_and_proptest_and_skips_ui_unit(self):
        stdout, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator coordinator-config",
                "ORDER_UP_CARGO_P_ARGS": "-p coordinator -p coordinator-config",
                "ORDER_UP_CHANGED_FILES": "crates/coordinator-config/src/lib.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                ["cargo", "fmt", "--all", "--check"],
                [
                    "nix",
                    "develop",
                    ".#fuzz",
                    "--no-update-lock-file",
                    "--command",
                    "bash",
                    "scripts/fuzz/fuzz.sh",
                    "check",
                ],
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-config",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                    "-A",
                    "clippy::double_must_use",
                ],
                [
                    "env",
                    "PROPTEST_CASES=256",
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "coordinator",
                    "--test",
                    "properties",
                ],
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-config",
                    "--no-tests=fail",
                ],
                [
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-config",
                    "--doc",
                ],
            ],
        )
        self.assertIn("ui-unit: skipping (no matching changed files)", stdout)

    def test_metrics_crate_scopes_and_skips_fuzz_proptest_and_ui_unit(self):
        stdout, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator coordinator-metrics",
                "ORDER_UP_CARGO_P_ARGS": "-p coordinator -p coordinator-metrics",
                "ORDER_UP_CHANGED_FILES": "crates/coordinator-metrics/src/lib.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                ["cargo", "fmt", "--all", "--check"],
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-metrics",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                    "-A",
                    "clippy::double_must_use",
                ],
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-metrics",
                    "--no-tests=fail",
                ],
                [
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-metrics",
                    "--doc",
                ],
            ],
        )
        self.assertIn("fuzz: skipping (no matching changed files)", stdout)
        self.assertIn("proptest: skipping (no matching changed files)", stdout)
        self.assertIn("ui-unit: skipping (no matching changed files)", stdout)

    def test_infra_crate_scopes_with_fuzz_and_proptest_and_skips_ui_unit(self):
        stdout, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator coordinator-infra",
                "ORDER_UP_CARGO_P_ARGS": "-p coordinator -p coordinator-infra",
                "ORDER_UP_CHANGED_FILES": "crates/coordinator-infra/src/db.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                ["cargo", "fmt", "--all", "--check"],
                [
                    "nix",
                    "develop",
                    ".#fuzz",
                    "--no-update-lock-file",
                    "--command",
                    "bash",
                    "scripts/fuzz/fuzz.sh",
                    "check",
                ],
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-infra",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                    "-A",
                    "clippy::double_must_use",
                ],
                [
                    "env",
                    "PROPTEST_CASES=256",
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "coordinator",
                    "--test",
                    "properties",
                ],
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-infra",
                    "--no-tests=fail",
                ],
                [
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-infra",
                    "--doc",
                ],
            ],
        )
        self.assertIn("ui-unit: skipping (no matching changed files)", stdout)

    def test_social_crate_non_auth_scopes_and_skips_fuzz_proptest_and_ui_unit(self):
        stdout, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator coordinator-social",
                "ORDER_UP_CARGO_P_ARGS": "-p coordinator -p coordinator-social",
                "ORDER_UP_CHANGED_FILES": "crates/coordinator-social/src/feedback/store.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                ["cargo", "fmt", "--all", "--check"],
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-social",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                    "-A",
                    "clippy::double_must_use",
                ],
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-social",
                    "--no-tests=fail",
                ],
                [
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "coordinator",
                    "-p",
                    "coordinator-social",
                    "--doc",
                ],
            ],
        )
        self.assertIn("fuzz: skipping (no matching changed files)", stdout)
        self.assertIn("proptest: skipping (no matching changed files)", stdout)
        self.assertIn("ui-unit: skipping (no matching changed files)", stdout)

    def test_social_crate_users_auth_path_runs_fuzz_and_proptest(self):
        for changed in (
            "crates/coordinator-social/src/users/password.rs",
            "crates/coordinator-social/src/lib.rs",
            "crates/coordinator-social/Cargo.toml",
        ):
            with self.subTest(changed=changed):
                stdout, _, cmds = self.run_gate(
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_PACKAGES": "coordinator coordinator-social",
                        "ORDER_UP_CARGO_P_ARGS": "-p coordinator -p coordinator-social",
                        "ORDER_UP_CHANGED_FILES": changed,
                    }
                )
                self.assertEqual(
                    cmds,
                    [
                        ["cargo", "fmt", "--all", "--check"],
                        [
                            "nix",
                            "develop",
                            ".#fuzz",
                            "--no-update-lock-file",
                            "--command",
                            "bash",
                            "scripts/fuzz/fuzz.sh",
                            "check",
                        ],
                        [
                            "cargo",
                            "clippy",
                            "--locked",
                            "-p",
                            "coordinator",
                            "-p",
                            "coordinator-social",
                            "--all-targets",
                            "--",
                            "-D",
                            "warnings",
                            "-A",
                            "clippy::double_must_use",
                        ],
                        [
                            "env",
                            "PROPTEST_CASES=256",
                            "cargo",
                            "test",
                            "--locked",
                            "-p",
                            "coordinator",
                            "--test",
                            "properties",
                        ],
                        [
                            "cargo",
                            "nextest",
                            "run",
                            "--locked",
                            "-p",
                            "coordinator",
                            "-p",
                            "coordinator-social",
                            "--no-tests=fail",
                        ],
                        [
                            "cargo",
                            "test",
                            "--locked",
                            "-p",
                            "coordinator",
                            "-p",
                            "coordinator-social",
                            "--doc",
                        ],
                    ],
                )
                self.assertIn("ui-unit: skipping (no matching changed files)", stdout)

    def test_competitions_crate_scopes_with_fuzz_and_proptest_and_skips_ui_unit(self):
        for changed in (
            "crates/coordinator-competitions/src/competitions/payout.rs",
            "crates/coordinator-competitions/src/invoices/payout_watcher.rs",
            "crates/coordinator-competitions/src/recovery/publisher.rs",
            "crates/coordinator-competitions/src/leaderboard/mod.rs",
        ):
            with self.subTest(changed=changed):
                stdout, _, cmds = self.run_gate(
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_PACKAGES": "coordinator coordinator-competitions",
                        "ORDER_UP_CARGO_P_ARGS": "-p coordinator -p coordinator-competitions",
                        "ORDER_UP_CHANGED_FILES": changed,
                    }
                )
                self.assertEqual(
                    cmds,
                    [
                        ["cargo", "fmt", "--all", "--check"],
                        [
                            "nix",
                            "develop",
                            ".#fuzz",
                            "--no-update-lock-file",
                            "--command",
                            "bash",
                            "scripts/fuzz/fuzz.sh",
                            "check",
                        ],
                        [
                            "cargo",
                            "clippy",
                            "--locked",
                            "-p",
                            "coordinator",
                            "-p",
                            "coordinator-competitions",
                            "--all-targets",
                            "--",
                            "-D",
                            "warnings",
                            "-A",
                            "clippy::double_must_use",
                        ],
                        [
                            "env",
                            "PROPTEST_CASES=256",
                            "cargo",
                            "test",
                            "--locked",
                            "-p",
                            "coordinator",
                            "--test",
                            "properties",
                        ],
                        [
                            "cargo",
                            "nextest",
                            "run",
                            "--locked",
                            "-p",
                            "coordinator",
                            "-p",
                            "coordinator-competitions",
                            "--no-tests=fail",
                        ],
                        [
                            "cargo",
                            "test",
                            "--locked",
                            "-p",
                            "coordinator",
                            "-p",
                            "coordinator-competitions",
                            "--doc",
                        ],
                    ],
                )
                self.assertIn("ui-unit: skipping (no matching changed files)", stdout)

    def test_custody_path_runs_full_coordinator_proptest_and_fuzz(self):
        _, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator",
                "ORDER_UP_CARGO_P_ARGS": "-p coordinator",
                "ORDER_UP_CHANGED_FILES": "crates/coordinator/src/startup.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                ["cargo", "fmt", "--all", "--check"],
                [
                    "nix",
                    "develop",
                    ".#fuzz",
                    "--no-update-lock-file",
                    "--command",
                    "bash",
                    "scripts/fuzz/fuzz.sh",
                    "check",
                ],
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "coordinator",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                    "-A",
                    "clippy::double_must_use",
                ],
                [
                    "env",
                    "PROPTEST_CASES=256",
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "coordinator",
                    "--test",
                    "properties",
                ],
                ["cargo", "nextest", "run", "--locked", "-p", "coordinator", "--no-tests=fail"],
                ["cargo", "test", "--locked", "-p", "coordinator", "--doc"],
            ],
        )

    def test_cargo_p_args_fallback_without_order_up_packages(self):
        _, _, cmds = self.run_gate(
            "--factory-phase",
            "tests",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_CARGO_P_ARGS": "-p coordinator-ark-swap",
            },
        )
        self.assertEqual(
            cmds,
            [
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "coordinator-ark-swap",
                    "--no-tests=fail",
                ],
                ["cargo", "test", "--locked", "-p", "coordinator-ark-swap", "--doc"],
            ],
        )

    def test_docs_only_skips_all_phases(self):
        _, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_CHANGED_FILES": "docs/RECOVERY.md",
            }
        )
        self.assertEqual(cmds, [])

    def test_e2e_unit_only_runs_only_ui_unit(self):
        _, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_CHANGED_FILES": "e2e/unit/auth-wallet.test.cjs",
            }
        )
        self.assertEqual(cmds, [UI_UNIT])

    def test_gate_tests_phase_runs_directly(self):
        _, _, cmds = self.run_gate("--factory-phase", "gate-tests")
        self.assertEqual(cmds, [GATE_TESTS])

    def test_factory_phase_never_reskips_selected_phase(self):
        # Even if ORDER_UP_CHANGED_FILES only lists synth.rs, --factory-phase fuzz must run
        # because Order Up explicitly selected that phase.
        _, _, cmds = self.run_gate(
            "--factory-phase",
            "fuzz",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator-synth",
                "ORDER_UP_CHANGED_FILES": "crates/synth/src/bin/synth.rs",
            },
        )
        self.assertEqual(
            cmds,
            [
                [
                    "nix",
                    "develop",
                    ".#fuzz",
                    "--no-update-lock-file",
                    "--command",
                    "bash",
                    "scripts/fuzz/fuzz.sh",
                    "check",
                ]
            ],
        )

    def test_unmatched_non_doc_changed_files_fail_closed(self):
        for path in ("scripts/local-gate.sh", "config/e2e.toml", ".github/workflows/ci.yml"):
            with self.subTest(path=path):
                _, _, cmds_clippy = self.run_gate(
                    "--factory-phase",
                    "clippy",
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_CHANGED_FILES": path,
                    },
                )
                self.assertEqual(cmds_clippy, [FULL_CLIPPY])

                _, _, cmds_all = self.run_gate(
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_CHANGED_FILES": path,
                    }
                )
                self.assertIn(FULL_CLIPPY, cmds_all)
                self.assertIn(FULL_NEXTEST, cmds_all)
                self.assertIn(FULL_PROPTEST, cmds_all)
                self.assertIn(GATE_TESTS, cmds_all)

    def test_truncated_or_malformed_scope_json_fails_closed(self):
        for scope_json in ('{"tier":"scoped","truncated":true}', "{not-valid-json"):
            with self.subTest(scope_json=scope_json):
                _, stderr, cmds = self.run_gate(
                    "--factory-phase",
                    "tests",
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_PACKAGES": "coordinator-synth",
                        "ORDER_UP_NEXTEST_FILTER": "test(api::routes::pages::)",
                        "ORDER_UP_CHANGED_FILES": "docs/RECOVERY.md",
                        "ORDER_UP_SCOPE_JSON": scope_json,
                    },
                )
                self.assertIn("failing closed to full workspace", stderr)
                self.assertEqual(cmds, [FULL_NEXTEST, FULL_DOCTEST])

    def test_multiline_packages_and_non_workspace_package_fail_closed(self):
        # Multiline ORDER_UP_PACKAGES
        _, _, cmds_ml = self.run_gate(
            "--factory-phase",
            "clippy",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator\ncoordinator-synth",
                "ORDER_UP_CHANGED_FILES": "docs/RECOVERY.md",
            },
        )
        self.assertEqual(cmds_ml, [FULL_CLIPPY])

        # Multiline ORDER_UP_CARGO_P_ARGS
        _, _, cmds_ml_args = self.run_gate(
            "--factory-phase",
            "clippy",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_CARGO_P_ARGS": "-p coordinator\n-p coordinator-synth",
                "ORDER_UP_CHANGED_FILES": "docs/RECOVERY.md",
            },
        )
        self.assertEqual(cmds_ml_args, [FULL_CLIPPY])

        # Non-workspace crate name ("serde") must fail closed to --workspace even if docs changed
        _, _, cmds_ext = self.run_gate(
            "--factory-phase",
            "tests",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "serde",
                "ORDER_UP_CHANGED_FILES": "docs/RECOVERY.md",
            },
        )
        self.assertEqual(cmds_ext, [FULL_NEXTEST, FULL_DOCTEST])

    def test_whitespace_only_and_unsafe_nextest_filter_handling(self):
        # Whitespace-only filter is treated as unset (runs unfiltered + doctests)
        _, stderr_ws, cmds_ws = self.run_gate(
            "--factory-phase",
            "tests",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator",
                "ORDER_UP_NEXTEST_FILTER": "   \t  ",
            },
        )
        self.assertEqual(stderr_ws, "")
        self.assertEqual(
            cmds_ws,
            [
                ["cargo", "nextest", "run", "--locked", "-p", "coordinator", "--no-tests=fail"],
                ["cargo", "test", "--locked", "-p", "coordinator", "--doc"],
            ],
        )

        # Unsafe leading '-' filter warns and runs unfiltered package tests + doctests
        _, stderr_bad, cmds_bad = self.run_gate(
            "--factory-phase",
            "tests",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator",
                "ORDER_UP_NEXTEST_FILTER": "  --workspace",
            },
        )
        self.assertIn("ignoring unsafe ORDER_UP_NEXTEST_FILTER", stderr_bad)
        self.assertEqual(
            cmds_bad,
            [
                ["cargo", "nextest", "run", "--locked", "-p", "coordinator", "--no-tests=fail"],
                ["cargo", "test", "--locked", "-p", "coordinator", "--doc"],
            ],
        )

    def test_fail_closed_on_missing_or_malformed_scope_vars(self):
        _, _, cmds = self.run_gate(
            "--factory-phase",
            "clippy",
            env_overrides={"ORDER_UP_TIER": "scoped"},
        )
        self.assertEqual(cmds, [FULL_CLIPPY])

        _, _, cmds_bad = self.run_gate(
            "--factory-phase",
            "clippy",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_CARGO_P_ARGS": "--all-features",
            },
        )
        self.assertEqual(cmds_bad, [FULL_CLIPPY])

        _, _, cmds_unk = self.run_gate(
            "--factory-phase",
            "proptest",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "nonexistent-crate",
            },
        )
        self.assertEqual(cmds_unk, [FULL_PROPTEST])

    def test_wraps_commands_in_nix_develop_outside_nix_shell(self):
        _, _, cmds = self.run_gate(
            "--factory-phase",
            "clippy",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "coordinator-synth",
            },
            in_nix_shell=False,
        )
        self.assertEqual(
            cmds,
            [
                [
                    "nix",
                    "develop",
                    "--no-update-lock-file",
                    "--command",
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "coordinator-synth",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                    "-A",
                    "clippy::double_must_use",
                ],
            ],
        )


class FuzzScriptCachedirTagTest(unittest.TestCase):
    FUZZ_SCRIPT = REPO_ROOT / "scripts" / "fuzz" / "fuzz.sh"
    CARGO_TAG_HEADER = (
        "Signature: 8a477f597d28d172789f06886806bc55\n"
        "# This file is a cache directory tag created by cargo.\n"
    )

    def _make_temp_checkout(self):
        tmp = tempfile.TemporaryDirectory()
        root = Path(tmp.name)
        fuzz_script_dst = root / "scripts" / "fuzz" / "fuzz.sh"
        fuzz_script_dst.parent.mkdir(parents=True)
        shutil.copy2(self.FUZZ_SCRIPT, fuzz_script_dst)
        targets_dir = root / "fuzz" / "fuzz_targets"
        targets_dir.mkdir(parents=True)
        (targets_dir / "sample.rs").write_text("fn main() {}\n", encoding="utf-8")
        stub_bin = root / "stub-bin"
        stub_bin.mkdir()
        stub_cargo = stub_bin / "cargo"
        stub_cargo.write_text("#!/usr/bin/env bash\nexit 0\n", encoding="utf-8")
        stub_cargo.chmod(stub_cargo.stat().st_mode | stat.S_IXUSR)
        return tmp, root, fuzz_script_dst, stub_bin

    def test_fuzz_check_creates_cargo_cachedir_tag_in_target(self):
        tmp, root, fuzz_script, stub_bin = self._make_temp_checkout()
        self.addCleanup(tmp.cleanup)
        env = os.environ.copy()
        env["PATH"] = f"{stub_bin}:{env.get('PATH', '')}"

        proc = subprocess.run(
            ["bash", str(fuzz_script), "check"],
            cwd=root,
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, f"stdout={proc.stdout}\nstderr={proc.stderr}")
        tag = root / "target" / "CACHEDIR.TAG"
        self.assertTrue(tag.is_file(), "fuzz.sh check must tag target/ with CACHEDIR.TAG")
        self.assertTrue(tag.read_text(encoding="utf-8").startswith(self.CARGO_TAG_HEADER))
        self.assertTrue((root / "target" / "fuzz" / "logs").is_dir())

    def test_fuzz_list_does_not_create_target_and_existing_tag_is_preserved(self):
        tmp, root, fuzz_script, stub_bin = self._make_temp_checkout()
        self.addCleanup(tmp.cleanup)
        env = os.environ.copy()
        env["PATH"] = f"{stub_bin}:{env.get('PATH', '')}"

        proc_list = subprocess.run(
            ["bash", str(fuzz_script), "list"],
            cwd=root,
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(proc_list.returncode, 0, proc_list.stderr)
        self.assertEqual(proc_list.stdout.strip(), "sample")
        self.assertFalse((root / "target").exists())

        (root / "target").mkdir()
        existing = root / "target" / "CACHEDIR.TAG"
        existing.write_text("custom-tag\n", encoding="utf-8")
        proc_check = subprocess.run(
            ["bash", str(fuzz_script), "check"],
            cwd=root,
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(proc_check.returncode, 0, proc_check.stderr)
        self.assertEqual(existing.read_text(encoding="utf-8"), "custom-tag\n")


if __name__ == "__main__":
    unittest.main()
