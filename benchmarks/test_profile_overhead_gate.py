"""Unit and mocked end-to-end tests for benchmarks/profile_overhead_gate.py."""

from __future__ import annotations

import contextlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import profile_overhead_gate as gate  # noqa: E402


def _make_fake_jdk(root: Path) -> Path:
    """Create a minimal fake JDK directory with bin/java and bin/javac."""
    bin_dir = root / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    for tool in ("java", "javac"):
        p = bin_dir / tool
        p.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        p.chmod(0o755)
    return root


def _make_fake_repo_artifacts(root: Path) -> dict[str, Path]:
    """Create placeholder agent, plugin, init script, and gradlew files."""
    jdk = _make_fake_jdk(root / "jdk")
    agent_jar = root / "rewind-agent-all.jar"
    agent_jar.write_text("fake-agent", encoding="utf-8")
    plugin_jar = root / "rewind-gradle-plugin-0.1.0.jar"
    plugin_jar.write_text("fake-plugin", encoding="utf-8")
    init_script = root / "rewind-profile-init.gradle.kts"
    init_script.write_text("// fake init\n", encoding="utf-8")
    gradlew = root / "gradlew"
    gradlew.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    gradlew.chmod(0o755)
    return {
        "java_home": jdk,
        "agent_jar": agent_jar,
        "plugin_jar": plugin_jar,
        "init_script": init_script,
        "gradlew": gradlew,
    }


def _valid_capsule() -> dict[str, object]:
    return {
        "schemaVersion": "rewind-capsule/v1",
        "buildOutcome": "FAILED",
        "tasks": [{"taskPath": ":failingBuild", "outcome": "FAILED"}],
        "failures": [{"kind": "TASK_FAILURE", "taskPath": ":failingBuild"}],
    }


def _valid_tier1_events() -> dict[str, object]:
    return {
        "schemaVersion": "rewind-tier1-events/v1",
        "events": [{"seq": 1, "kind": "THREAD_START", "thread": "worker-1"}],
        "exceptionChain": [{"type": "java.lang.RuntimeException", "message": "boom"}],
    }


def _valid_sync_sketch(*, auto_sampled: bool = False) -> dict[str, object]:
    detail = "monitor enter sampled@2" if auto_sampled else "monitor enter"
    return {
        "schemaVersion": "rewind-sync-sketch/v1",
        "failureSeq": 42,
        "events": [
            {"seq": 10, "kind": "MONITOR_ENTER", "thread": "pool-1-thread-1", "detail": detail},
            {"seq": 11, "kind": "EXECUTOR_SUBMIT", "thread": "main", "detail": "submit"},
        ],
        "edges": [{"fromSeq": 11, "toSeq": 10, "kind": "FORK"}],
    }


class OverheadMathAndEvaluationTests(unittest.TestCase):
    """Tests for compute_overhead_pct and evaluate_gate_results."""

    def test_median_aggregation_and_positive_overhead(self) -> None:
        # Outlier 9.0 should not distort median (1.000 vs 1.015 => +1.5%)
        metrics = gate.compute_overhead_pct(
            [1.000, 1.000, 9.000, 0.990, 1.010],
            [1.015, 1.015, 8.500, 1.005, 1.025],
        )
        self.assertAlmostEqual(metrics.baseline_median_s, 1.000, places=6)
        self.assertAlmostEqual(metrics.tier_median_s, 1.015, places=6)
        self.assertAlmostEqual(metrics.overhead_pct, 1.5, places=6)
        self.assertAlmostEqual(metrics.effective_overhead_pct, 1.5, places=6)
        self.assertGreater(metrics.baseline_stdev_s, 0.0)

    def test_negative_jitter_is_preserved_and_clamped_to_zero_effective(self) -> None:
        metrics = gate.compute_overhead_pct([2.000, 2.000, 2.000], [1.990, 1.990, 1.990])
        self.assertLess(metrics.overhead_pct, 0.0)
        self.assertAlmostEqual(metrics.overhead_pct, -0.5, places=6)
        self.assertAlmostEqual(metrics.effective_overhead_pct, 0.0, places=6)

        res = gate.TierGateResult(
            tier="tier0",
            budget_pct=1.0,
            metrics=metrics,
            zero_disk_writes_on_pass=True,
            failure_artifact_present=True,
            artifact_validation=gate.validate_capsule_v1(_valid_capsule()),
            kill_switch_verified=True,
        )
        evaluation = gate.evaluate_gate_results([res])
        self.assertTrue(evaluation.overall_passed)
        self.assertTrue(evaluation.tier_evaluations["tier0"].within_budget)

    def test_compute_overhead_rejects_empty_or_non_positive_baseline(self) -> None:
        with self.assertRaises(ValueError):
            gate.compute_overhead_pct([], [1.0])
        with self.assertRaises(ValueError):
            gate.compute_overhead_pct([1.0], [])
        with self.assertRaises(ValueError):
            gate.compute_overhead_pct([0.0, 0.0], [1.0, 1.0])

    def test_strict_budgets_for_all_three_tiers_and_auto_sampled_status(self) -> None:
        tier0_pass = gate.TierGateResult(
            tier="tier0",
            budget_pct=1.0,
            metrics=gate.compute_overhead_pct([2.0], [2.018]),  # +0.9% <= 1.0%
            zero_disk_writes_on_pass=True,
            failure_artifact_present=True,
            artifact_validation=gate.validate_capsule_v1(_valid_capsule()),
            kill_switch_verified=True,
        )
        tier1_pass = gate.TierGateResult(
            tier="tier1",
            budget_pct=2.0,
            metrics=gate.compute_overhead_pct([2.0], [2.038]),  # +1.9% <= 2.0%
            zero_disk_writes_on_pass=True,
            failure_artifact_present=True,
            artifact_validation=gate.validate_tier1_events_v1(_valid_tier1_events()),
        )
        tier2_pass = gate.TierGateResult(
            tier="tier2",
            budget_pct=5.0,
            metrics=gate.compute_overhead_pct([2.0], [2.090]),  # +4.5% <= 5.0%
            zero_disk_writes_on_pass=True,
            failure_artifact_present=True,
            artifact_validation=gate.validate_sync_sketch_v1(
                _valid_sync_sketch(auto_sampled=True)
            ),
        )
        ev_pass = gate.evaluate_gate_results([tier0_pass, tier1_pass, tier2_pass])
        self.assertTrue(ev_pass.overall_passed)
        self.assertTrue(ev_pass.tier_evaluations["tier2"].auto_sampled)

        # Exceed tier1 2.0% budget -> gate must fail
        tier1_fail = gate.TierGateResult(
            tier="tier1",
            budget_pct=2.0,
            metrics=gate.compute_overhead_pct([2.0], [2.050]),  # +2.5% > 2.0%
            zero_disk_writes_on_pass=True,
            failure_artifact_present=True,
            artifact_validation=gate.validate_tier1_events_v1(_valid_tier1_events()),
        )
        ev_fail = gate.evaluate_gate_results([tier0_pass, tier1_fail, tier2_pass])
        self.assertFalse(ev_fail.overall_passed)
        self.assertFalse(ev_fail.tier_evaluations["tier1"].within_budget)
        self.assertFalse(ev_fail.tier_evaluations["tier1"].passed)


class SchemaValidatorTests(unittest.TestCase):
    """Tests for validate_capsule_v1, validate_tier1_events_v1, and validate_sync_sketch_v1."""

    def test_validate_capsule_v1_accepts_valid_and_rejects_invalid(self) -> None:
        ok = gate.validate_capsule_v1(_valid_capsule())
        self.assertTrue(ok.valid, ok.errors)
        self.assertEqual(ok.details["failure_count"], 1)

        for bad in (
            "not-a-dict",
            {**_valid_capsule(), "schemaVersion": "rewind-capsule/v0"},
            {**_valid_capsule(), "buildOutcome": "PASSED"},
            {**_valid_capsule(), "failures": []},
            {k: v for k, v in _valid_capsule().items() if k != "tasks"},
        ):
            res = gate.validate_capsule_v1(bad)
            self.assertFalse(res.valid, f"Expected invalid capsule for {bad!r}")

    def test_validate_tier1_events_v1_accepts_valid_and_rejects_invalid(self) -> None:
        ok = gate.validate_tier1_events_v1(_valid_tier1_events())
        self.assertTrue(ok.valid, ok.errors)
        self.assertEqual(ok.details["event_count"], 1)
        self.assertEqual(ok.details["exception_chain_count"], 1)

        # Also accepts exceptionChain nested on event if top-level omitted
        nested = {
            "schemaVersion": "rewind-tier1-events/v1",
            "events": [
                {
                    "seq": 1,
                    "kind": "UNCAUGHT_EXCEPTION",
                    "exceptionChain": [{"type": "RuntimeException"}],
                }
            ],
        }
        self.assertTrue(gate.validate_tier1_events_v1(nested).valid)

        for bad in (
            [],
            {**_valid_tier1_events(), "schemaVersion": "wrong/v1"},
            {**_valid_tier1_events(), "events": []},
            {**_valid_tier1_events(), "exceptionChain": []},
            {"schemaVersion": "rewind-tier1-events/v1", "events": [{"seq": 1}]},
        ):
            res = gate.validate_tier1_events_v1(bad)
            self.assertFalse(res.valid, f"Expected invalid tier1 events for {bad!r}")

    def test_validate_sync_sketch_v1_accepts_valid_detects_sampling_and_rejects_invalid(self) -> None:
        plain = gate.validate_sync_sketch_v1(_valid_sync_sketch(auto_sampled=False))
        self.assertTrue(plain.valid, plain.errors)
        self.assertFalse(plain.details["auto_sampled"])

        sampled = gate.validate_sync_sketch_v1(_valid_sync_sketch(auto_sampled=True))
        self.assertTrue(sampled.valid, sampled.errors)
        self.assertTrue(sampled.details["auto_sampled"])

        sampled_via_flag = gate.validate_sync_sketch_v1(
            {**_valid_sync_sketch(auto_sampled=False), "droppedEvents": 3}
        )
        self.assertTrue(sampled_via_flag.valid)
        self.assertTrue(sampled_via_flag.details["auto_sampled"])

        for bad in (
            None,
            {**_valid_sync_sketch(), "schemaVersion": "rewind-sync-sketch/v0"},
            {**_valid_sync_sketch(), "failureSeq": None},
            {**_valid_sync_sketch(), "failureSeq": True},
            {**_valid_sync_sketch(), "events": []},
            {**_valid_sync_sketch(), "events": [{"seq": 1, "kind": "PURE_COMPUTE"}]},
            {**_valid_sync_sketch(), "edges": "not-a-list"},
        ):
            res = gate.validate_sync_sketch_v1(bad)
            self.assertFalse(res.valid, f"Expected invalid sync sketch for {bad!r}")


class PersistenceGateEnforcementTests(unittest.TestCase):
    """Tests ensuring persistence and kill-switch violations fail strict evaluation."""

    def test_pass_run_disk_write_fails_even_within_latency_budget(self) -> None:
        res = gate.TierGateResult(
            tier="tier1",
            budget_pct=2.0,
            metrics=gate.compute_overhead_pct([1.0], [1.001]),  # 0.1% <= 2.0%
            zero_disk_writes_on_pass=False,
            pass_run_unexpected_files=("tier1-events.json",),
            failure_artifact_present=True,
            artifact_validation=gate.validate_tier1_events_v1(_valid_tier1_events()),
        )
        ev = gate.evaluate_gate_results([res])
        self.assertFalse(ev.overall_passed)
        self.assertFalse(ev.tier_evaluations["tier1"].persistence_ok)
        self.assertIn("unexpected files written", ev.failure_reasons[0])

    def test_missing_failure_artifact_fails_even_within_latency_budget(self) -> None:
        res = gate.TierGateResult(
            tier="tier2",
            budget_pct=5.0,
            metrics=gate.compute_overhead_pct([1.0], [1.010]),  # 1.0% <= 5.0%
            zero_disk_writes_on_pass=True,
            failure_artifact_present=False,
            artifact_validation=None,
        )
        ev = gate.evaluate_gate_results([res])
        self.assertFalse(ev.overall_passed)
        self.assertFalse(ev.tier_evaluations["tier2"].persistence_ok)
        self.assertFalse(ev.tier_evaluations["tier2"].validation_ok)

    def test_kill_switch_failure_causes_gate_failure(self) -> None:
        res = gate.TierGateResult(
            tier="tier0",
            budget_pct=1.0,
            metrics=gate.compute_overhead_pct([2.0], [2.005]),
            zero_disk_writes_on_pass=True,
            failure_artifact_present=True,
            artifact_validation=gate.validate_capsule_v1(_valid_capsule()),
            kill_switch_verified=False,
        )
        ev = gate.evaluate_gate_results([res])
        self.assertFalse(ev.overall_passed)
        self.assertFalse(ev.tier_evaluations["tier0"].kill_switch_ok)


class MockedEndToEndGateTests(unittest.TestCase):
    """End-to-end mocked tests covering run_gate and main(['--json', '--strict'])."""

    def _build_mock_runner(
        self,
        *,
        durations_by_mode: dict[str, float],
        leak_tier1_on_pass: bool = False,
        leak_capsule_on_kill_switch: bool = False,
        tier2_auto_sampled: bool = False,
    ):
        """Return a mock subprocess runner + deterministic perf_counter clock."""
        clock = {"now": 100.0}

        def fake_perf_counter() -> float:
            return clock["now"]

        def fake_runner(cmd: list[str], **kwargs) -> subprocess.CompletedProcess[str]:
            cwd = Path(kwargs["cwd"]) if kwargs.get("cwd") else None
            joined = " ".join(cmd)

            # Determine simulated wall time and side effects
            if "javac" in Path(cmd[0]).name:
                clock["now"] += 0.05
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

            if Path(cmd[0]).name == "gradlew":
                if "classes" in cmd:
                    clock["now"] += 0.1
                    return subprocess.CompletedProcess(cmd, 0, stdout="BUILD SUCCESSFUL", stderr="")
                if "failingBuild" in cmd:
                    clock["now"] += 0.2
                    if cwd is not None:
                        reports = cwd / "build" / "reports" / "rewind"
                        if "-Prewind.profile=tier0" in cmd:
                            reports.mkdir(parents=True, exist_ok=True)
                            (reports / "capsule-v1.json").write_text(
                                json.dumps(_valid_capsule()), encoding="utf-8"
                            )
                        elif "-Prewind.profile=off" in cmd and leak_capsule_on_kill_switch:
                            reports.mkdir(parents=True, exist_ok=True)
                            (reports / "capsule-v1.json").write_text(
                                json.dumps(_valid_capsule()), encoding="utf-8"
                            )
                    return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="FAILURE")

                # workload task
                if "-Prewind.profile=off" in cmd:
                    clock["now"] += durations_by_mode["tier0_base"]
                else:
                    clock["now"] += durations_by_mode["tier0"]
                return subprocess.CompletedProcess(cmd, 0, stdout="STEADY_OK=1", stderr="")

            # JVM workload invocations
            is_fail = "--fail" in cmd
            agent_arg = next((a for a in cmd if a.startswith("-javaagent:")), None)
            if agent_arg is None:
                clock["now"] += durations_by_mode["jvm_base"]
                return subprocess.CompletedProcess(cmd, 0, stdout="PASS", stderr="")

            if "tier=tier1" in agent_arg:
                out_path = Path(agent_arg.split("eventsOut=")[1].split(",")[0])
                clock["now"] += durations_by_mode["tier1"]
                if is_fail or leak_tier1_on_pass:
                    out_path.parent.mkdir(parents=True, exist_ok=True)
                    out_path.write_text(
                        json.dumps(_valid_tier1_events()), encoding="utf-8"
                    )
                return subprocess.CompletedProcess(
                    cmd, 1 if is_fail else 0, stdout="", stderr="err" if is_fail else ""
                )

            if "tier=tier2" in agent_arg:
                out_path = Path(agent_arg.split("sketchOut=")[1].split(",")[0])
                clock["now"] += durations_by_mode["tier2"]
                if is_fail:
                    out_path.parent.mkdir(parents=True, exist_ok=True)
                    out_path.write_text(
                        json.dumps(_valid_sync_sketch(auto_sampled=tier2_auto_sampled)),
                        encoding="utf-8",
                    )
                return subprocess.CompletedProcess(
                    cmd, 1 if is_fail else 0, stdout="", stderr="err" if is_fail else ""
                )

            raise AssertionError(f"Unexpected command in mock runner: {joined}")

        return fake_runner, fake_perf_counter

    def test_main_strict_json_passes_and_writes_json_out(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rewind-gate-test-") as tmp:
            tmp_path = Path(tmp)
            artifacts = _make_fake_repo_artifacts(tmp_path)
            json_out = tmp_path / "out" / "report.json"

            fake_runner, fake_clock = self._build_mock_runner(
                durations_by_mode={
                    "tier0_base": 2.000,
                    "tier0": 2.010,  # +0.5% <= 1.0%
                    "jvm_base": 1.600,
                    "tier1": 1.624,  # +1.5% <= 2.0%
                    "tier2": 1.664,  # +4.0% <= 5.0%
                },
                tier2_auto_sampled=True,
            )

            stdout_buf = io.StringIO()
            with (
                mock.patch.object(gate.time, "perf_counter", side_effect=fake_clock),
                mock.patch.object(gate.subprocess, "run", side_effect=fake_runner),
                contextlib.redirect_stdout(stdout_buf),
            ):
                exit_code = gate.main(
                    [
                        "--tiers",
                        "tier0,tier1,tier2",
                        "--warmup",
                        "1",
                        "--iterations",
                        "3",
                        "--java-home",
                        str(artifacts["java_home"]),
                        "--agent-jar",
                        str(artifacts["agent_jar"]),
                        "--plugin-jar",
                        str(artifacts["plugin_jar"]),
                        "--init-script",
                        str(artifacts["init_script"]),
                        "--json",
                        "--json-out",
                        str(json_out),
                        "--strict",
                    ]
                )

            # Note: main() passes default gradlew unless mocked via find_gradlew or repo_root;
            # verify report structure and exit code 0 when repo has java/gradlew.
            self.assertEqual(exit_code, 0, stdout_buf.getvalue())
            parsed = json.loads(stdout_buf.getvalue())
            self.assertEqual(parsed["schemaVersion"], "rewind-profile-overhead-gate/v1")
            self.assertTrue(parsed["overall_passed"])
            self.assertEqual(set(parsed["tiers"].keys()), {"tier0", "tier1", "tier2"})
            self.assertAlmostEqual(parsed["tiers"]["tier0"]["overhead_pct"], 0.5, places=3)
            self.assertAlmostEqual(parsed["tiers"]["tier1"]["overhead_pct"], 1.5, places=3)
            self.assertAlmostEqual(parsed["tiers"]["tier2"]["overhead_pct"], 4.0, places=3)
            self.assertTrue(parsed["tiers"]["tier2"]["auto_sampled"])
            self.assertTrue(parsed["tiers"]["tier0"]["kill_switch_verified"])
            self.assertTrue(json_out.is_file())
            self.assertEqual(json.loads(json_out.read_text(encoding="utf-8")), parsed)

    def test_main_strict_exits_1_when_budget_exceeded(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rewind-gate-test-") as tmp:
            tmp_path = Path(tmp)
            artifacts = _make_fake_repo_artifacts(tmp_path)

            fake_runner, fake_clock = self._build_mock_runner(
                durations_by_mode={
                    "tier0_base": 2.000,
                    "tier0": 2.010,
                    "jvm_base": 1.600,
                    "tier1": 1.680,  # +5.0% > 2.0% budget!
                    "tier2": 1.640,
                }
            )

            stdout_buf = io.StringIO()
            with (
                mock.patch.object(gate.time, "perf_counter", side_effect=fake_clock),
                mock.patch.object(gate.subprocess, "run", side_effect=fake_runner),
                contextlib.redirect_stdout(stdout_buf),
            ):
                exit_code = gate.main(
                    [
                        "--tiers",
                        "tier1,tier2",
                        "--warmup",
                        "0",
                        "--iterations",
                        "2",
                        "--java-home",
                        str(artifacts["java_home"]),
                        "--agent-jar",
                        str(artifacts["agent_jar"]),
                        "--json",
                        "--strict",
                    ]
                )

            self.assertEqual(exit_code, 1)
            parsed = json.loads(stdout_buf.getvalue())
            self.assertFalse(parsed["overall_passed"])
            self.assertFalse(parsed["tiers"]["tier1"]["within_budget"])
            self.assertTrue(parsed["tiers"]["tier2"]["passed"])

    def test_main_strict_exits_1_when_pass_run_leaks_files(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rewind-gate-test-") as tmp:
            tmp_path = Path(tmp)
            artifacts = _make_fake_repo_artifacts(tmp_path)

            fake_runner, fake_clock = self._build_mock_runner(
                durations_by_mode={
                    "tier0_base": 2.000,
                    "tier0": 2.005,
                    "jvm_base": 1.600,
                    "tier1": 1.605,  # well under budget, but leaks file on pass!
                    "tier2": 1.610,
                },
                leak_tier1_on_pass=True,
            )

            stdout_buf = io.StringIO()
            with (
                mock.patch.object(gate.time, "perf_counter", side_effect=fake_clock),
                mock.patch.object(gate.subprocess, "run", side_effect=fake_runner),
                contextlib.redirect_stdout(stdout_buf),
            ):
                exit_code = gate.main(
                    [
                        "--tiers",
                        "tier1",
                        "--warmup",
                        "0",
                        "--iterations",
                        "2",
                        "--java-home",
                        str(artifacts["java_home"]),
                        "--agent-jar",
                        str(artifacts["agent_jar"]),
                        "--json",
                        "--strict",
                    ]
                )

            self.assertEqual(exit_code, 1)
            parsed = json.loads(stdout_buf.getvalue())
            self.assertFalse(parsed["overall_passed"])
            self.assertFalse(parsed["tiers"]["tier1"]["zero_disk_writes_on_pass"])
            self.assertEqual(
                parsed["tiers"]["tier1"]["pass_run_unexpected_files"],
                ["tier1-events.json"],
            )

    def test_run_gate_strict_detects_tier0_kill_switch_leak(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rewind-gate-test-") as tmp:
            tmp_path = Path(tmp)
            artifacts = _make_fake_repo_artifacts(tmp_path)

            fake_runner, fake_clock = self._build_mock_runner(
                durations_by_mode={
                    "tier0_base": 2.000,
                    "tier0": 2.005,
                    "jvm_base": 1.600,
                    "tier1": 1.610,
                    "tier2": 1.620,
                },
                leak_capsule_on_kill_switch=True,
            )

            with mock.patch.object(gate.time, "perf_counter", side_effect=fake_clock):
                report = gate.run_gate(
                    tiers=("tier0",),
                    warmup=0,
                    iterations=2,
                    java_home=artifacts["java_home"],
                    plugin_jar=artifacts["plugin_jar"],
                    init_script=artifacts["init_script"],
                    gradlew=artifacts["gradlew"],
                    runner=fake_runner,
                )

            self.assertFalse(report["overall_passed"])
            self.assertFalse(report["tiers"]["tier0"]["kill_switch_verified"])
            self.assertFalse(report["tiers"]["tier0"]["passed"])


class CliAndDiscoveryTests(unittest.TestCase):
    """Tests for parse_tiers and JDK / macOS stub detection."""

    def test_parse_tiers_dedupes_and_rejects_unknown(self) -> None:
        self.assertEqual(gate.parse_tiers("tier2,tier0,tier2"), ("tier2", "tier0"))
        with self.assertRaises(ValueError):
            gate.parse_tiers("")
        with self.assertRaises(ValueError):
            gate.parse_tiers("tier0,tier99")

    def test_rejects_macos_java_stub(self) -> None:
        self.assertTrue(gate._is_macos_java_stub(Path("/usr/bin/java")))
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(FileNotFoundError):
                gate.find_java_home(tmp)

    def test_calibration_scales_long_work_iters(self) -> None:
        clock = {"now": 0.0}

        def fake_clock() -> float:
            return clock["now"]

        def fast_runner(cmd: list[str], **kwargs) -> subprocess.CompletedProcess[str]:
            clock["now"] += 0.25  # 600M in 0.25s -> 2.0s => 4.8B (clamped below 10B)
            return subprocess.CompletedProcess(cmd, 0, stdout="PASS", stderr="")

        with mock.patch.object(gate.time, "perf_counter", side_effect=fake_clock):
            jvm_iters = gate._calibrate_jvm_work_iters(
                Path("java"),
                Path("classes"),
                {},
                runner=fast_runner,
            )
            tier0_iters = gate._calibrate_tier0_work_iters(
                Path("java"),
                Path("classes"),
                {},
                runner=fast_runner,
            )

        self.assertEqual(jvm_iters, 4_800_000_000)
        self.assertEqual(tier0_iters, 36_800_000_000)
        self.assertIn("Long.parseLong", gate._profile_workload_java_source())
        self.assertIn("Long.parseLong", gate._tier0_steady_workload_java_source())
        self.assertIn("cfTotal", gate._profile_workload_java_source())


if __name__ == "__main__":
    unittest.main()
