"""Unit and integration tests for benchmarks/idoft_benchmark.py."""

from __future__ import annotations

import contextlib
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import textwrap
from typing import Optional
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import idoft_benchmark  # noqa: E402


EXPECTED_CATEGORIES = (
    "async_wait",
    "concurrency_race",
    "test_order_dependency",
    "collection_order",
    "spurious_wakeup",
    "clock_skew",
)


def _write_mock_python(path: Path, *, fail_case: Optional[str] = None) -> None:
    """Create a lightweight mock Python executable supporting `-c 'import pytest'` and `-m pytest`."""
    script = textwrap.dedent(
        f"""\
        #!{sys.executable}
        import sys

        args = sys.argv[1:]
        if len(args) >= 2 and args[0] == "-c":
            raise SystemExit(0)

        target = args[-1] if args else ""
        fail_case = {repr(fail_case)}
        if fail_case and fail_case in target:
            raise SystemExit(1)
        raise SystemExit(0)
        """
    )
    path.write_text(script, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def _write_mock_java(path: Path, *, fail_class: Optional[str] = None) -> None:
    """Create a lightweight mock java/javac executable for JVM mock E2E tests."""
    script = textwrap.dedent(
        f"""\
        #!{sys.executable}
        import sys

        args = sys.argv[1:]
        if "-version" in args:
            print('openjdk version "17.0.0"')
            raise SystemExit(0)
        if "-d" in args:
            raise SystemExit(0)
        fail_cls = {repr(fail_class)}
        if fail_cls and any(fail_cls in a for a in args):
            raise SystemExit(1)
        raise SystemExit(0)
        """
    )
    path.write_text(script, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def _write_mock_rewind(
    path: Path,
    *,
    log_path: Optional[Path] = None,
    miss_target: Optional[str] = None,
    fp_target: Optional[str] = None,
    non_replayable_target: Optional[str] = None,
    harness_error_target: Optional[str] = None,
) -> None:
    """Create a mock executable ``rewind`` script handling both ``check`` and ``triage``."""
    script = textwrap.dedent(
        f"""\
        #!{sys.executable}
        import json
        import sys

        argv = sys.argv[1:]
        log_file = {repr(str(log_path)) if log_path else "None"}
        if log_file is not None:
            with open(log_file, "a", encoding="utf-8") as fh:
                fh.write(json.dumps(argv) + "\\n")

        subcmd = argv[0] if argv else ""
        target = argv[-1] if argv else ""
        runtime = "python"
        if "--runtime" in argv:
            runtime = argv[argv.index("--runtime") + 1]

        miss_target = {repr(miss_target)}
        fp_target = {repr(fp_target)}
        non_replay_target = {repr(non_replayable_target)}
        harness_target = {repr(harness_error_target)}

        def _matches(pattern):
            return bool(pattern) and (pattern in target)

        if subcmd == "triage":
            is_fixed = ("_fixed" in target) or ("Fixed" in target)
            if _matches(harness_target):
                payload = {{
                    "category": "harness_error",
                    "orderDependent": False,
                    "runsExecuted": 1,
                    "isolatedStatus": None,
                    "failingRunId": None,
                    "zeroSteps": True,
                    "unmanagedThreadsObserved": 0,
                }}
                print(json.dumps(payload))
                raise SystemExit(1)
            if _matches(non_replay_target):
                payload = {{
                    "category": "outside_managed_boundary",
                    "orderDependent": False,
                    "runsExecuted": 1,
                    "isolatedStatus": "pass",
                    "failingRunId": None,
                    "zeroSteps": False,
                    "unmanagedThreadsObserved": 1,
                }}
                print(json.dumps(payload))
                raise SystemExit(0)
            if not is_fixed:
                if _matches(miss_target):
                    payload = {{
                        "category": "concurrency_or_timing",
                        "orderDependent": False,
                        "runsExecuted": 4,
                        "isolatedStatus": "pass",
                        "failingRunId": None,
                        "zeroSteps": False,
                        "unmanagedThreadsObserved": 0,
                    }}
                    print(json.dumps(payload))
                    raise SystemExit(0)
                payload = {{
                    "category": "order_dependency",
                    "orderDependent": True,
                    "runsExecuted": 2,
                    "isolatedStatus": "pass",
                    "failingRunId": "ord0001",
                    "zeroSteps": False,
                    "unmanagedThreadsObserved": 0,
                }}
                print(json.dumps(payload))
                raise SystemExit(0)

            if _matches(fp_target):
                payload = {{
                    "category": "order_dependency",
                    "orderDependent": True,
                    "runsExecuted": 2,
                    "isolatedStatus": "pass",
                    "failingRunId": "fpord1",
                    "zeroSteps": False,
                    "unmanagedThreadsObserved": 0,
                }}
                print(json.dumps(payload))
                raise SystemExit(0)

            payload = {{
                "category": "concurrency_or_timing",
                "orderDependent": False,
                "runsExecuted": 4,
                "isolatedStatus": "pass",
                "failingRunId": None,
                "zeroSteps": False,
                "unmanagedThreadsObserved": 0,
            }}
            print(json.dumps(payload))
            raise SystemExit(0)

        # subcmd == "check"
        seeds = 50
        if "--seeds" in argv:
            seeds = int(argv[argv.index("--seeds") + 1])

        is_buggy = target.endswith("::test_buggy") or target.endswith("Buggy")
        is_non_replay = _matches(non_replay_target)

        if _matches(harness_target):
            payload = {{
                "runtime": runtime,
                "totalSchedules": 0,
                "distinctSchedules": 0,
                "passed": 0,
                "failed": 0,
                "harnessErrors": 1,
                "firstFailure": None,
                "retainedPassing": [],
                "failedRuns": [],
                "harnessErrorRuns": [{{"runId": "herr01", "seed": 0, "replayable": False}}],
            }}
            print(json.dumps(payload))
            raise SystemExit(1)

        if is_buggy and not _matches(miss_target):
            fail_seed = min(2, max(0, seeds - 1))
            fail_rec = {{
                "runId": f"fail{{fail_seed:04d}}",
                "seed": fail_seed,
                "status": "fail",
                "replayable": not is_non_replay,
            }}
            payload = {{
                "runtime": runtime,
                "totalSchedules": seeds,
                "distinctSchedules": max(2, min(seeds, 6)),
                "passed": max(0, seeds - 2),
                "failed": min(2, seeds),
                "harnessErrors": 0,
                "firstFailure": fail_rec,
                "retainedPassing": [{{"runId": "pass0000", "seed": 0, "replayable": True}}],
                "failedRuns": [fail_rec],
            }}
            print(json.dumps(payload))
            raise SystemExit(1)

        if (not is_buggy) and _matches(fp_target):
            fail_rec = {{
                "runId": "fp0001",
                "seed": 1 if seeds > 1 else 0,
                "status": "fail",
                "replayable": not is_non_replay,
            }}
            payload = {{
                "runtime": runtime,
                "totalSchedules": seeds,
                "distinctSchedules": 2,
                "passed": max(0, seeds - 1),
                "failed": 1,
                "harnessErrors": 0,
                "firstFailure": fail_rec,
                "retainedPassing": [],
                "failedRuns": [fail_rec],
            }}
            print(json.dumps(payload))
            raise SystemExit(1)

        passing_rec = {{"runId": "pass0001", "seed": 0}}
        if is_non_replay:
            passing_rec["replayable"] = False
        payload = {{
            "runtime": runtime,
            "totalSchedules": seeds,
            "distinctSchedules": min(seeds, 4),
            "passed": seeds,
            "failed": 0,
            "harnessErrors": 0,
            "firstFailure": None,
            "retainedPassing": [passing_rec],
            "failedRuns": [],
        }}
        if is_non_replay:
            payload["unmanagedThreadsObserved"] = 1
        print(json.dumps(payload))
        raise SystemExit(0)
        """
    )
    path.write_text(script, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


class IdoftBenchmarkTests(unittest.TestCase):
    """Tests for benchmarks/idoft_benchmark.py."""

    def test_corpus_registry_coverage(self) -> None:
        self.assertGreaterEqual(len(idoft_benchmark.PAIR_CASES), 15)
        self.assertGreaterEqual(len(idoft_benchmark.PAIR_CASES), 16)
        self.assertEqual(idoft_benchmark.CATEGORIES, EXPECTED_CATEGORIES)

        py_pairs = [p for p in idoft_benchmark.PAIR_CASES if p.lang == "python"]
        jvm_pairs = [p for p in idoft_benchmark.PAIR_CASES if p.lang == "jvm"]
        self.assertGreaterEqual(len(py_pairs), 6)
        self.assertGreaterEqual(len(jvm_pairs), 6)

        for cat in EXPECTED_CATEGORIES:
            self.assertTrue(
                any(p.lang == "python" and p.category == cat for p in idoft_benchmark.PAIR_CASES),
                f"Missing Python pair for category {cat}",
            )
            self.assertTrue(
                any(p.lang == "jvm" and p.category == cat for p in idoft_benchmark.PAIR_CASES),
                f"Missing JVM pair for category {cat}",
            )

        pair_ids = [p.case_id for p in idoft_benchmark.PAIR_CASES]
        self.assertEqual(len(pair_ids), len(set(pair_ids)))

        py_clean = [c for c in idoft_benchmark.CLEAN_CASES if c.lang == "python"]
        jvm_clean = [c for c in idoft_benchmark.CLEAN_CASES if c.lang == "jvm"]
        self.assertEqual(len(py_clean), 4)
        self.assertEqual(len(jvm_clean), 4)

    def test_materialize_workspace_structure(self) -> None:
        pairs, cleans = idoft_benchmark.select_cases(lang="all")
        with tempfile.TemporaryDirectory() as tmp:
            ws = idoft_benchmark.materialize_workspace(
                Path(tmp),
                pairs,
                cleans,
                repo_root=idoft_benchmark.default_repo_root(),
            )
            pyproject = (ws.py_project_dir / "pyproject.toml").read_text(encoding="utf-8")
            self.assertIn("[tool.rewindpy]", pyproject)
            self.assertIn('runner = "pytest"', pyproject)

            for pair in pairs:
                if pair.lang == "python":
                    tf = ws.py_project_dir / "tests" / f"test_{pair.case_id}.py"
                    self.assertTrue(tf.is_file(), f"Missing {tf}")
                    if pair.mode == "triage":
                        fixed_tf = ws.py_project_dir / "tests" / f"test_{pair.case_id}_fixed.py"
                        self.assertTrue(fixed_tf.is_file(), f"Missing {fixed_tf}")
                else:
                    assert pair.buggy_class_name and pair.fixed_class_name
                    self.assertTrue((ws.jvm_src_dir / f"{pair.buggy_class_name}.java").is_file())
                    self.assertTrue((ws.jvm_src_dir / f"{pair.fixed_class_name}.java").is_file())

            for clean in cleans:
                if clean.lang == "python":
                    self.assertTrue(
                        (ws.py_project_dir / "tests" / f"test_{clean.case_id}.py").is_file()
                    )
                else:
                    assert clean.class_name
                    self.assertTrue((ws.jvm_src_dir / f"{clean.class_name}.java").is_file())

            junit_stub = ws.jvm_src_dir / "org" / "junit" / "jupiter" / "api" / "Test.java"
            self.assertTrue(junit_stub.is_file())
            self.assertIn("@Retention(RetentionPolicy.RUNTIME)", junit_stub.read_text(encoding="utf-8"))
            self.assertTrue((ws.jvm_src_dir / "NativeOrderRunner.java").is_file())

    def test_plain_python_fixed_and_clean_pass(self) -> None:
        repo_root = idoft_benchmark.default_repo_root()
        py_exe = idoft_benchmark.resolve_native_python(None, None, repo_root)
        if py_exe is None:
            self.skipTest("No Python interpreter with pytest available")

        pairs, cleans = idoft_benchmark.select_cases(lang="python")
        with tempfile.TemporaryDirectory() as tmp:
            ws = idoft_benchmark.materialize_workspace(
                Path(tmp),
                pairs,
                cleans,
                repo_root=repo_root,
            )

            for pair in pairs:
                if pair.mode == "triage":
                    target = f"tests/test_{pair.case_id}_fixed.py"
                else:
                    target = f"tests/test_{pair.case_id}.py::test_fixed"
                plain_env = {k: v for k, v in os.environ.items() if k != "PYTEST_ADDOPTS"}
                proc = subprocess.run(
                    [str(py_exe), "-m", "pytest", "-q", target],
                    cwd=str(ws.py_project_dir),
                    env=plain_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(
                    proc.returncode,
                    0,
                    f"Plain pytest failed on fixed test {target}:\n{proc.stdout}\n{proc.stderr}",
                )

            for clean in cleans:
                target = f"tests/test_{clean.case_id}.py::test_clean"
                plain_env = {k: v for k, v in os.environ.items() if k != "PYTEST_ADDOPTS"}
                proc = subprocess.run(
                    [str(py_exe), "-m", "pytest", "-q", target],
                    cwd=str(ws.py_project_dir),
                    env=plain_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                if proc.returncode != 0 and clean.case_id == "py_clean_http_server":
                    combined = proc.stdout + "\n" + proc.stderr
                    if "PermissionError" in combined or "Operation not permitted" in combined:
                        continue
                self.assertEqual(
                    proc.returncode,
                    0,
                    f"Plain pytest failed on clean test {target}:\n{proc.stdout}\n{proc.stderr}",
                )

    def test_end_to_end_mock_rewind_check_and_triage(self) -> None:
        pairs, cleans = idoft_benchmark.select_cases(lang="all")
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            mock_rewind = tmp_path / "rewind"
            mock_python = tmp_path / "mock_python"
            mock_jdk = tmp_path / "mock_jdk"
            (mock_jdk / "bin").mkdir(parents=True)
            mock_javac = mock_jdk / "bin" / "javac"
            mock_java = mock_jdk / "bin" / "java"
            invocations_log = tmp_path / "invocations.jsonl"
            out_json = tmp_path / "report.json"
            out_md = tmp_path / "report.md"

            _write_mock_rewind(mock_rewind, log_path=invocations_log)
            _write_mock_python(mock_python)
            _write_mock_java(mock_javac)
            _write_mock_java(mock_java)

            old_java_home = os.environ.get("JAVA_HOME")
            os.environ["JAVA_HOME"] = str(mock_jdk)
            try:
                stdout_json = io.StringIO()
                with contextlib.redirect_stdout(stdout_json):
                    rc_json = idoft_benchmark.main(
                        [
                            "--rewind-bin",
                            str(mock_rewind),
                            "--python",
                            str(mock_python),
                            "--native-runs",
                            "4",
                            "--rewind-seeds",
                            "10",
                            "--jobs",
                            "2",
                            "--json",
                            "--out",
                            str(out_json),
                            "--strict",
                        ]
                    )
                self.assertEqual(rc_json, 0)
                report = json.loads(stdout_json.getvalue())
                self.assertEqual(json.loads(out_json.read_text(encoding="utf-8")), report)

                summary = report["summary"]
                self.assertEqual(summary["total_pairs"], len(pairs))
                self.assertEqual(summary["total_clean_cases"], len(cleans))
                self.assertEqual(summary["clean_run_rate_pct"], 100.0)
                self.assertEqual(summary["buggy_detection_rate_rewind_pct"], 100.0)
                self.assertEqual(summary["buggy_detection_rate_native_pct"], 0.0)
                self.assertEqual(summary["false_alarm_rate_pct"], 0.0)
                self.assertEqual(summary["total_harness_errors"], 0)
                self.assertGreater(summary["mean_rewind_repro_rate_pct"], 0.0)
                self.assertEqual(summary["mean_native_repro_rate_pct"], 0.0)
                self.assertIsNotNone(summary["median_rewind_ttff_s"])
                self.assertIsNone(summary["median_native_ttff_s"])
                self.assertIsNotNone(summary["median_rewind_seeds_to_first_fail"])

                # Markdown stdout + --out report.md
                stdout_md = io.StringIO()
                with contextlib.redirect_stdout(stdout_md):
                    rc_md = idoft_benchmark.main(
                        [
                            "--rewind-bin",
                            str(mock_rewind),
                            "--python",
                            str(mock_python),
                            "--native-runs",
                            "2",
                            "--rewind-seeds",
                            "6",
                            "--jobs",
                            "2",
                            "--out",
                            str(out_md),
                            "--strict",
                        ]
                    )
                self.assertEqual(rc_md, 0)
                md_text = stdout_md.getvalue()
                self.assertIn("## Summary KPIs", md_text)
                self.assertIn("## Buggy / Fixed Pairs", md_text)
                self.assertIn("## Clean Integration Patterns", md_text)
                self.assertIn("Clean-Run Rate (fixed + clean) | 100.00%", md_text)
                self.assertEqual(out_md.read_text(encoding="utf-8").strip(), md_text.strip())
            finally:
                if old_java_home is None:
                    os.environ.pop("JAVA_HOME", None)
                else:
                    os.environ["JAVA_HOME"] = old_java_home

            invocations = [
                json.loads(line)
                for line in invocations_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            triage_calls = [args for args in invocations if args and args[0] == "triage"]
            check_calls = [args for args in invocations if args and args[0] == "check"]
            self.assertGreaterEqual(len(triage_calls), 4)
            self.assertGreaterEqual(len(check_calls), 20)
            self.assertTrue(
                any("--order-seeds" in c and "JvmOrderLeakBuggyTest" in c for c in triage_calls)
            )
            self.assertTrue(
                any(
                    "--order-seeds" in c and "test_py_test_order_global_leak.py" in c[-1]
                    for c in triage_calls
                )
            )
            self.assertTrue(any("--clock-chaos" in c for c in check_calls))
            self.assertTrue(any("--spurious-wakeups" in c for c in check_calls))
            self.assertTrue(any("--collection-shuffle" in c for c in check_calls))
            self.assertTrue(any("--stale-reads" in c for c in check_calls))

    def test_strict_exit_codes_and_metric_edge_cases(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            mock_python = tmp_path / "mock_python"
            _write_mock_python(mock_python)

            scenarios = [
                ("miss", {"miss_target": "py_kombu_pool_toctou"}, "concurrency_race"),
                ("fp_fixed", {"fp_target": "::test_fixed"}, "concurrency_race"),
                ("fp_clean", {"fp_target": "py_clean_subprocess_timeout"}, "clean_integration"),
                ("non_replayable", {"non_replayable_target": "py_kombu_pool_toctou"}, "concurrency_race"),
                ("harness_error", {"harness_error_target": "py_kombu_pool_toctou"}, "concurrency_race"),
            ]
            for label, kwargs, cat in scenarios:
                mock_bin = tmp_path / f"rewind_{label}"
                _write_mock_rewind(mock_bin, **kwargs)
                with contextlib.redirect_stdout(io.StringIO()):
                    rc_non_strict = idoft_benchmark.main(
                        [
                            "--rewind-bin",
                            str(mock_bin),
                            "--python",
                            str(mock_python),
                            "--lang",
                            "python",
                            "--categories",
                            cat,
                            "--native-runs",
                            "2",
                            "--rewind-seeds",
                            "4",
                            "--jobs",
                            "1",
                        ]
                    )
                    rc_strict = idoft_benchmark.main(
                        [
                            "--rewind-bin",
                            str(mock_bin),
                            "--python",
                            str(mock_python),
                            "--lang",
                            "python",
                            "--categories",
                            cat,
                            "--native-runs",
                            "2",
                            "--rewind-seeds",
                            "4",
                            "--jobs",
                            "1",
                            "--strict",
                        ]
                    )
                self.assertEqual(rc_non_strict, 0, f"Expected 0 without --strict for {label}")
                self.assertEqual(rc_strict, 1, f"Expected 1 with --strict for {label}")

    def test_cli_validation_and_category_filter(self) -> None:
        with self.assertRaises(ValueError):
            idoft_benchmark.select_cases(categories_arg="does_not_exist")
        pairs, cleans = idoft_benchmark.select_cases(
            lang="jvm",
            categories_arg="clock_skew,spurious_wakeup",
        )
        self.assertEqual(
            [p.case_id for p in pairs],
            ["jvm_okio_spurious_wakeup", "jvm_clock_skew_expiry"],
        )
        self.assertEqual(cleans, [])

        for bad_flag in (["--native-runs", "0"], ["--rewind-seeds", "0"], ["--jobs", "0"]):
            with self.assertRaises(SystemExit):
                idoft_benchmark.main(bad_flag)


if __name__ == "__main__":
    unittest.main()
