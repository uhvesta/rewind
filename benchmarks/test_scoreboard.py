"""Unit and integration tests for benchmarks/scoreboard.py."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import textwrap
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import scoreboard  # noqa: E402


EXPECTED_CATEGORIES = (
    "data_race",
    "one_line_increment",
    "lost_wakeup",
    "deadlock",
    "check_then_act",
    "stale_read",
    "spurious_wakeup",
    "timer_step_cost_margin",
    "collection_order_flake",
)


def _find_pytest_python(repo_root: Path) -> Path | None:
    """Locate a Python executable that has pytest installed."""
    candidates = [
        repo_root / "examples" / "py-uv-project" / ".venv" / "bin" / "python",
        Path(sys.executable),
    ]
    for cand in candidates:
        if not cand.is_file():
            continue
        probe = subprocess.run(
            [str(cand), "-c", "import pytest"],
            capture_output=True,
            text=True,
            check=False,
        )
        if probe.returncode == 0:
            return cand
    return None


def _write_mock_rewind(
    path: Path,
    *,
    miss_category: str | None = None,
    fp_category: str | None = None,
    log_path: Path | None = None,
) -> None:
    """Create a mock executable ``rewind`` script that records invocations and emits JSON."""
    script = textwrap.dedent(
        f"""\
        #!{sys.executable}
        import json
        import sys
        from pathlib import Path

        argv = sys.argv[1:]
        log_file = {repr(str(log_path)) if log_path else "None"}
        if log_file is not None:
            with open(log_file, "a", encoding="utf-8") as fh:
                fh.write(json.dumps(argv) + "\\n")

        seeds = 20
        if "--seeds" in argv:
            seeds = int(argv[argv.index("--seeds") + 1])

        target = argv[-1]
        is_buggy = target.endswith("::test_buggy")
        stem = Path(target.split("::")[0]).stem
        category = stem.removeprefix("test_")

        miss_cat = {repr(miss_category)}
        fp_cat = {repr(fp_category)}

        if is_buggy:
            if category == miss_cat:
                payload = {{
                    "runtime": "python",
                    "totalSchedules": seeds,
                    "distinctSchedules": 4,
                    "passed": seeds,
                    "failed": 0,
                    "firstFailure": None,
                    "retainedPassing": [{{"runId": "pass0001", "seed": 0, "eventHash": "sha256:aa"}}],
                    "failedRuns": [],
                }}
                print(json.dumps(payload))
                raise SystemExit(0)

            fail_seed = (EXPECTED_FAIL_SEED := {{
                "data_race": 2,
                "one_line_increment": 1,
                "lost_wakeup": 0,
                "deadlock": 4,
                "check_then_act": 2,
                "stale_read": 3,
                "spurious_wakeup": 1,
                "timer_step_cost_margin": 0,
                "collection_order_flake": 0,
            }}.get(category, 0))
            if fail_seed >= seeds:
                fail_seed = 0
            failed_runs = [
                {{
                    "runId": f"fail{{fail_seed:04d}}",
                    "seed": fail_seed,
                    "status": "fail",
                    "eventHash": "sha256:bb",
                }}
            ]
            payload = {{
                "runtime": "python",
                "totalSchedules": seeds,
                "distinctSchedules": max(2, min(seeds, 7)),
                "passed": seeds - 1,
                "failed": 1,
                "firstFailure": failed_runs[0],
                "retainedPassing": [{{"runId": "pass0001", "seed": 0, "eventHash": "sha256:aa"}}],
                "failedRuns": failed_runs,
            }}
            print(json.dumps(payload))
            raise SystemExit(1)

        if category == fp_cat:
            failed_runs = [{{"runId": "fp0001", "seed": 2, "status": "fail", "eventHash": "sha256:cc"}}]
            payload = {{
                "runtime": "python",
                "totalSchedules": seeds,
                "distinctSchedules": 3,
                "passed": seeds - 1,
                "failed": 1,
                "firstFailure": failed_runs[0],
                "retainedPassing": [],
                "failedRuns": failed_runs,
            }}
            print(json.dumps(payload))
            raise SystemExit(1)

        payload = {{
            "runtime": "python",
            "totalSchedules": seeds,
            "distinctSchedules": 3,
            "passed": seeds,
            "failed": 0,
            "firstFailure": None,
            "retainedPassing": [{{"runId": "pass0001", "seed": 0, "eventHash": "sha256:dd"}}],
            "failedRuns": [],
        }}
        print(json.dumps(payload))
        raise SystemExit(0)
        """
    )
    path.write_text(script, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


class ScoreboardTests(unittest.TestCase):
    """Tests for benchmarks/scoreboard.py."""

    def test_all_nine_categories_registered(self) -> None:
        categories = tuple(c.category for c in scoreboard.BENCHMARK_CASES)
        self.assertEqual(categories, EXPECTED_CATEGORIES)
        self.assertEqual(len(categories), 9)

    def test_materialize_project_structure_and_config(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            suite_dir = Path(tmp) / "suite"
            scoreboard.materialize_project(
                suite_dir,
                scoreboard.BENCHMARK_CASES,
                repo_root=scoreboard.default_repo_root(),
            )
            pyproject = (suite_dir / "pyproject.toml").read_text(encoding="utf-8")
            self.assertIn("[tool.rewindpy]", pyproject)
            self.assertIn('runner = "pytest"', pyproject)
            # Ensure default shared-op preemption is not overridden to line.
            self.assertNotIn('preempt_on = "line"', pyproject)

            for cat in EXPECTED_CATEGORIES:
                test_file = suite_dir / "tests" / f"test_{cat}.py"
                self.assertTrue(test_file.is_file(), f"Missing {test_file}")
                src = test_file.read_text(encoding="utf-8")
                self.assertIn("def test_buggy(", src)
                self.assertIn("def test_fixed(", src)

    def test_fixed_tests_pass_under_plain_pytest(self) -> None:
        repo_root = scoreboard.default_repo_root()
        py_exe = _find_pytest_python(repo_root)
        if py_exe is None:
            self.skipTest("No Python interpreter with pytest available")

        with tempfile.TemporaryDirectory() as tmp:
            suite_dir = Path(tmp) / "suite"
            scoreboard.materialize_project(
                suite_dir,
                scoreboard.BENCHMARK_CASES,
                repo_root=repo_root,
            )
            plain_env = {k: v for k, v in os.environ.items() if k != "PYTEST_ADDOPTS"}
            proc = subprocess.run(
                [str(py_exe), "-m", "pytest", "-v", "-k", "test_fixed"],
                cwd=str(suite_dir),
                env=plain_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                proc.returncode,
                0,
                f"Plain pytest failed on fixed tests:\n{proc.stdout}\n{proc.stderr}",
            )
            self.assertIn("9 passed", proc.stdout)

    def test_parse_json_and_seeds_to_first_fail(self) -> None:
        passing = scoreboard.parse_check_json_payload(
            json.dumps(
                {
                    "totalSchedules": 20,
                    "distinctSchedules": 5,
                    "passed": 20,
                    "failed": 0,
                    "firstFailure": None,
                    "failedRuns": [],
                }
            ),
            exit_code=0,
        )
        self.assertEqual(passing.passed, 20)
        self.assertEqual(passing.failed, 0)
        self.assertEqual(passing.distinct_schedules, 5)
        self.assertIsNone(passing.seeds_to_first_fail)

        failing = scoreboard.parse_check_json_payload(
            json.dumps(
                {
                    "totalSchedules": 20,
                    "passed": 17,
                    "failed": 3,
                    "firstFailure": {"runId": "r4", "seed": 4},
                    "failedRuns": [
                        {"runId": "r4", "seed": 4},
                        {"runId": "r2", "seed": 2},
                    ],
                }
            ),
            exit_code=1,
        )
        self.assertEqual(failing.failed, 3)
        self.assertEqual(failing.seeds_to_first_fail, 3)
        self.assertIsNone(failing.distinct_schedules)

    def test_select_categories_validation(self) -> None:
        subset = scoreboard.select_cases("data_race,deadlock,data_race")
        self.assertEqual([c.category for c in subset], ["data_race", "deadlock"])
        with self.assertRaises(ValueError):
            scoreboard.select_cases("nonexistent_category")

    def test_end_to_end_with_mock_rewind_binary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            mock_bin = tmp_path / "rewind"
            invocations_log = tmp_path / "invocations.jsonl"
            _write_mock_rewind(mock_bin, log_path=invocations_log)

            json_out = tmp_path / "report.json"
            md_out = tmp_path / "report.md"

            stdout_buf = io.StringIO()
            with contextlib.redirect_stdout(stdout_buf):
                rc = scoreboard.main(
                    [
                        "--rewind-bin",
                        str(mock_bin),
                        "--seeds",
                        "12",
                        "--jobs",
                        "2",
                        "--strict",
                        "--json-out",
                        str(json_out),
                        "--markdown-out",
                        str(md_out),
                    ]
                )

            self.assertEqual(rc, 0)
            output = stdout_buf.getvalue()
            self.assertIn("| Category | Buggy Detected | Seeds to 1st Fail |", output)
            self.assertIn("| data_race | yes | 3 | 0 |", output)
            self.assertIn("| collection_order_flake | yes | 1 | 0 |", output)

            # Split stdout into Markdown table + JSON summary block and validate JSON.
            _, json_block = output.split("\n\n", 1)
            summary = json.loads(json_block)
            self.assertEqual(summary["total_categories"], 9)
            self.assertEqual(summary["buggy_detected_count"], 9)
            self.assertEqual(summary["total_fixed_false_positives"], 0)
            self.assertEqual(len(summary["results"]), 9)
            for row in summary["results"]:
                self.assertIn("category", row)
                self.assertIn("buggy_detected", row)
                self.assertIn("seeds_to_first_fail", row)
                self.assertIn("fixed_false_positives", row)
                self.assertTrue(row["buggy_detected"])
                self.assertIsInstance(row["seeds_to_first_fail"], int)
                self.assertEqual(row["fixed_false_positives"], 0)

            self.assertTrue(json_out.is_file())
            self.assertTrue(md_out.is_file())
            self.assertEqual(json.loads(json_out.read_text(encoding="utf-8")), summary)

            # Verify category-specific CLI flags passed to rewind check.
            invocations = [
                json.loads(line)
                for line in invocations_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual(len(invocations), 18)
            by_target = {args[-1]: args for args in invocations}

            one_line_args = by_target["tests/test_one_line_increment.py::test_buggy"]
            self.assertNotIn("--preempt-on", one_line_args)

            step_cost_args = by_target["tests/test_timer_step_cost_margin.py::test_buggy"]
            self.assertIn("--step-cost-ns", step_cost_args)
            self.assertEqual(step_cost_args[step_cost_args.index("--step-cost-ns") + 1], "1000000")

            shuffle_args = by_target["tests/test_collection_order_flake.py::test_buggy"]
            self.assertIn("--collection-shuffle", shuffle_args)

            spurious_args = by_target["tests/test_spurious_wakeup.py::test_buggy"]
            self.assertIn("--spurious-wakeups", spurious_args)

    def test_strict_exit_codes_on_missed_bug_or_false_positive(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            mock_miss = tmp_path / "rewind_miss"
            _write_mock_rewind(mock_miss, miss_category="data_race")
            with contextlib.redirect_stdout(io.StringIO()):
                rc_default = scoreboard.main(
                    ["--rewind-bin", str(mock_miss), "--categories", "data_race", "--seeds", "5"]
                )
                rc_strict = scoreboard.main(
                    [
                        "--rewind-bin",
                        str(mock_miss),
                        "--categories",
                        "data_race",
                        "--seeds",
                        "5",
                        "--strict",
                    ]
                )
            self.assertEqual(rc_default, 0)
            self.assertEqual(rc_strict, 1)

            mock_fp = tmp_path / "rewind_fp"
            _write_mock_rewind(mock_fp, fp_category="deadlock")
            with contextlib.redirect_stdout(io.StringIO()):
                rc_fp_strict = scoreboard.main(
                    [
                        "--rewind-bin",
                        str(mock_fp),
                        "--categories",
                        "deadlock",
                        "--seeds",
                        "5",
                        "--strict",
                    ]
                )
            self.assertEqual(rc_fp_strict, 1)


if __name__ == "__main__":
    unittest.main()
