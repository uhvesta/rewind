"""Unit and mock-integration tests for benchmarks/probe_suite.py."""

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
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import probe_suite  # noqa: E402


EXPECTED_PROBE_IDS = (
    "py_http_server_roundtrip",
    "py_http_server_async_wait",
    "py_subprocess_timeout_30",
    "py_multiprocessing_spawn_pool",
    "py_threadpoolexecutor",
    "jvm_chm_compute_if_absent",
    "jvm_synchronized_list_foreach",
    "jvm_http_server_roundtrip",
    "jvm_http_server_async_wait",
    "harness_stale_tmp_jar_ignored",
)


def _make_executable(path: Path, content: str) -> Path:
    """Write a script file and mark it executable."""
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


def _write_mock_javac(
    java_home: Path,
    log_path: Path | None = None,
    *,
    version_output: str = "javac 21.0.0",
    version_exit_code: int = 0,
) -> Path:
    """Create a fake JAVA_HOME/bin/javac executable that handles -version and emits .class files."""
    javac_path = java_home / "bin" / "javac"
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

        if "-version" in argv:
            if {repr(version_output)}:
                print({repr(version_output)}, file=sys.stderr)
            raise SystemExit({version_exit_code})

        out_dir = Path(argv[argv.index("-d") + 1])
        out_dir.mkdir(parents=True, exist_ok=True)
        for item in argv:
            if item.endswith(".java"):
                cls_name = Path(item).stem
                (out_dir / f"{{cls_name}}.class").write_bytes(b"\\xca\\xfe\\xba\\xbe")
        raise SystemExit(0)
        """
    )
    return _make_executable(javac_path, script)


def _write_mock_python(path: Path) -> Path:
    """Create a fake python executable supporting `-m pytest` for native baseline runs."""
    script = textwrap.dedent(
        f"""\
        #!{sys.executable}
        import sys
        raise SystemExit(0)
        """
    )
    return _make_executable(path, script)


def _write_mock_rewind(
    path: Path,
    *,
    log_path: Path | None = None,
    stale_check_path: Path | None = None,
    orphan_pid_out: Path | None = None,
    mode: str = "pass",
) -> Path:
    """Create a configurable mock `rewind` CLI executable."""
    script = textwrap.dedent(
        f"""\
        #!{sys.executable}
        import json
        import os
        import subprocess
        import sys
        import time
        from pathlib import Path

        argv = sys.argv[1:]
        log_file = {repr(str(log_path)) if log_path else "None"}
        if log_file is not None:
            record = {{
                "argv": argv,
                "cwd": os.getcwd(),
                "env_rewind_agent_jar": os.environ.get("REWIND_AGENT_JAR"),
                "env_java_home": os.environ.get("JAVA_HOME"),
                "env_path": os.environ.get("PATH"),
            }}
            with open(log_file, "a", encoding="utf-8") as fh:
                fh.write(json.dumps(record) + "\\n")

        mode = {repr(mode)}
        stale_check_path = {repr(str(stale_check_path)) if stale_check_path else "None"}
        orphan_pid_out = {repr(str(orphan_pid_out)) if orphan_pid_out else "None"}

        subcmd = argv[0] if argv else ""
        json_mode = "--json" in argv
        target = argv[-1] if argv else ""

        def flag_val(name, default=None):
            if name in argv:
                idx = argv.index(name)
                if idx + 1 < len(argv):
                    return argv[idx + 1]
            return default

        if subcmd == "check":
            seeds = int(flag_val("--seeds", "1"))
            seed = int(flag_val("--seed", "0"))

            if "StaleJarIgnoreProbe" in target:
                cwd_path = Path(os.getcwd())
                parent = cwd_path.parent
                top_jar = parent / "rewind-agent-all.jar"
                nested_jar = parent / "java" / "rewind-agent" / "build" / "libs" / "rewind-agent-all.jar"
                info = {{
                    "top_exists": top_jar.is_file(),
                    "nested_exists": nested_jar.is_file(),
                    "cargo_toml_exists": (parent / "Cargo.toml").exists(),
                    "has_agent_jar_flag": "--agent-jar" in argv,
                    "has_env_agent_jar": "REWIND_AGENT_JAR" in os.environ,
                }}
                if stale_check_path is not None:
                    Path(stale_check_path).write_text(json.dumps(info), encoding="utf-8")

                payload = {{
                    "runtime": "jvm",
                    "totalSchedules": seeds,
                    "distinctSchedules": 2,
                    "zeroStepRuns": 0,
                    "passed": seeds,
                    "failed": 0,
                    "harnessErrors": 0,
                    "firstFailure": None,
                    "retainedPassing": [
                        {{"runId": "stale001", "seed": 0, "status": "pass", "steps": 12, "eventHash": "sha256:stale"}}
                    ],
                    "failedRuns": [],
                }}
                print(json.dumps(payload))
                raise SystemExit(0)

            if "test_py_multiprocessing_spawn_pool" in target:
                pid_dir = Path(os.getcwd()) / "mp_pids"
                pid_dir.mkdir(parents=True, exist_ok=True)
                if mode == "orphan_pid":
                    proc = subprocess.Popen(
                        [sys.executable, "-c", "import time; time.sleep(30)"],
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                    )
                    (pid_dir / f"{{proc.pid}}.pid").write_text(str(proc.pid), encoding="utf-8")
                    if orphan_pid_out is not None:
                        Path(orphan_pid_out).write_text(str(proc.pid), encoding="utf-8")
                else:
                    proc = subprocess.Popen(
                        [sys.executable, "-c", "pass"],
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                    )
                    (pid_dir / f"{{proc.pid}}.pid").write_text(str(proc.pid), encoding="utf-8")
                    proc.wait(timeout=5)

                payload = {{
                    "runtime": "python",
                    "totalSchedules": seeds,
                    "distinctSchedules": 1,
                    "zeroStepRuns": 0,
                    "passed": seeds,
                    "failed": 0,
                    "harnessErrors": 0,
                    "firstFailure": None,
                    "retainedPassing": [
                        {{"runId": "mp0001", "seed": 0, "status": "pass", "steps": 5, "eventHash": "sha256:mp"}}
                    ],
                    "failedRuns": [],
                }}
                print(json.dumps(payload))
                raise SystemExit(0)

            if "test_py_http_server_async_wait" in target:
                deciding_step = 0 if mode == "py_deciding_step_zero" else 4
                fail_rec = {{
                    "runId": "pyfail01",
                    "seed": 3,
                    "status": "fail",
                    "steps": 14,
                    "eventHash": "sha256:pyfail01",
                    "failure": {{
                        "kind": "assertion",
                        "message": "Async worker did not finish",
                        "step": 14,
                        "location": {{
                            "file": "tests/test_py_http_server_async_wait.py",
                            "line": 52,
                            "function": "test_py_http_server_async_wait",
                        }},
                    }},
                }}
                payload = {{
                    "runtime": "python",
                    "totalSchedules": seeds,
                    "distinctSchedules": 5,
                    "zeroStepRuns": 0,
                    "passed": seeds - 1,
                    "failed": 1,
                    "harnessErrors": 0,
                    "firstFailure": fail_rec,
                    "analysis": {{
                        "failingRunId": "pyfail01",
                        "decidingStep": deciding_step,
                        "decidingRange": None,
                        "decidingEvent": {{
                            "step": deciding_step,
                            "t": 0,
                            "tid": "T0",
                            "kind": "STEP",
                            "op": "load",
                            "loc": "tests/test_py_http_server_async_wait.py:52",
                            "res": "",
                            "detail": "",
                        }},
                    }},
                    "retainedPassing": [],
                    "failedRuns": [fail_rec],
                }}
                print(json.dumps(payload))
                raise SystemExit(1)

            if "ProbeJvmHttpAsyncWait" in target:
                fail_hash = "sha256:jvmfail01"
                rerun_non_replayable = mode == "jvm_rerun_non_replayable" and (
                    str(flag_val("--store", "")).endswith("_rerun_json") or (seed == 2 and seeds == 1)
                )
                fail_rec = {{
                    "runId": "jvmfail01",
                    "seed": 2,
                    "status": "fail",
                    "steps": 18,
                    "eventHash": fail_hash,
                    "replayable": False if rerun_non_replayable else True,
                    "failure": {{
                        "kind": "assertion",
                        "message": "asyncCompleted was false",
                        "step": 18,
                        "location": {{
                            "file": "ProbeJvmHttpAsyncWait.java",
                            "line": 51,
                            "function": "main",
                        }},
                    }},
                }}
                if not json_mode:
                    if mode == "jvm_step0_text":
                        print("step 0 decides it")
                    else:
                        print("1 schedules (1 distinct, jvm): 0 passed, 1 failed (first failure: seed 2, run jvmfail01)")
                        print("step 7 decides it: T0 at ProbeJvmHttpAsyncWait.java:51")
                    raise SystemExit(1)

                payload = {{
                    "runtime": "jvm",
                    "totalSchedules": seeds,
                    "distinctSchedules": 4 if seeds > 1 else 1,
                    "zeroStepRuns": 0,
                    "passed": max(0, seeds - 1),
                    "failed": 1,
                    "harnessErrors": 0,
                    "firstFailure": fail_rec,
                    "retainedPassing": [],
                    "failedRuns": [fail_rec],
                }}
                print(json.dumps(payload))
                raise SystemExit(1)

            # Remaining passing probes (python or jvm)
            is_failing_target = False
            harness_errors = 1 if mode == "harness_error" else 0
            unmanaged = 2 if mode == "unmanaged_threads" else 0
            replayable_false = mode == "non_replayable"
            zero_steps = 1 if mode == "zero_steps" else 0

            retained_rec = {{
                "runId": "pass0001",
                "seed": 0,
                "status": "pass",
                "steps": 0 if zero_steps else 10,
                "eventHash": "sha256:pass0001",
            }}
            if replayable_false:
                retained_rec["replayable"] = False
            if unmanaged:
                retained_rec["unmanagedThreadsObserved"] = unmanaged

            payload = {{
                "runtime": "jvm" if "ProbeJvm" in target else "python",
                "totalSchedules": seeds,
                "distinctSchedules": 0 if zero_steps else max(1, min(seeds, 4)),
                "zeroStepRuns": zero_steps,
                "passed": seeds,
                "failed": 0,
                "harnessErrors": harness_errors,
                "firstFailure": None,
                "retainedPassing": [retained_rec],
                "failedRuns": [],
            }}
            if unmanaged:
                payload["unmanagedThreadsObserved"] = unmanaged
            print(json.dumps(payload))
            raise SystemExit(0)

        if subcmd == "replay":
            run_id = target
            identical = mode != "replay_diverge"
            event_hash = f"sha256:{{run_id}}"
            if mode == "replay_diverge":
                event_hash = "sha256:diverged"
            payload = {{
                "identical": identical,
                "parentRunId": run_id,
                "run": {{
                    "runId": f"{{run_id}}_rep",
                    "seed": 0,
                    "status": "divergence" if not identical else "fail",
                    "steps": 14,
                    "eventHash": event_hash,
                }},
            }}
            print(json.dumps(payload))
            raise SystemExit(0 if identical else 2)

        if subcmd == "inspect" and len(argv) >= 3 and argv[1] == "where":
            step = int(flag_val("--step", "0"))
            payload = {{
                "run_id": argv[2],
                "step": step,
                "max_step": 14,
                "event_at_step": {{"step": step, "loc": "tests/test_py_http_server_async_wait.py:52"}},
                "surrounding_events": [],
                "threads": {{}},
                "failure": None,
            }}
            print(json.dumps(payload))
            raise SystemExit(0)

        print(json.dumps({{"error": f"unexpected subcommand: {{subcmd}}"}}))
        raise SystemExit(2)
        """
    )
    return _make_executable(path, script)


@contextlib.contextmanager
def _temp_env(updates: dict[str, str | None]):
    """Temporarily set or unset environment variables."""
    saved = {k: os.environ.get(k) for k in updates}
    try:
        for k, v in updates.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        yield
    finally:
        for k, old in saved.items():
            if old is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = old


class ProbeSuiteTests(unittest.TestCase):
    """Tests for probe registration, materialization, CLI, and invariants."""

    def test_probe_registry_and_suite_filtering(self) -> None:
        self.assertEqual(len(probe_suite.PROBE_SPECS), 10)
        self.assertEqual(
            tuple(s.probe_id for s in probe_suite.PROBE_SPECS),
            EXPECTED_PROBE_IDS,
        )

        all_probes = probe_suite.select_probes("all")
        self.assertEqual(len(all_probes), 10)

        py_probes = probe_suite.select_probes("python")
        self.assertEqual(len(py_probes), 6)
        self.assertEqual(
            [s.probe_id for s in py_probes],
            [
                "py_http_server_roundtrip",
                "py_http_server_async_wait",
                "py_subprocess_timeout_30",
                "py_multiprocessing_spawn_pool",
                "py_threadpoolexecutor",
                "harness_stale_tmp_jar_ignored",
            ],
        )

        jvm_probes = probe_suite.select_probes("jvm")
        self.assertEqual(len(jvm_probes), 5)
        self.assertEqual(
            [s.probe_id for s in jvm_probes],
            [
                "jvm_chm_compute_if_absent",
                "jvm_synchronized_list_foreach",
                "jvm_http_server_roundtrip",
                "jvm_http_server_async_wait",
                "harness_stale_tmp_jar_ignored",
            ],
        )

        with self.assertRaises(ValueError):
            probe_suite.select_probes("invalid")

    def test_materialize_python_and_jvm_sources(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            py_dir = probe_suite.materialize_python_project(
                tmp_path / "py_proj",
                repo_root=probe_suite.default_repo_root(),
            )
            pyproject_text = (py_dir / "pyproject.toml").read_text(encoding="utf-8")
            self.assertIn('testpaths = ["tests"]', pyproject_text)
            self.assertIn('pythonpath = ["."]', pyproject_text)
            self.assertNotIn("preempt_on", pyproject_text)
            self.assertIn("rewindpy", pyproject_text)

            for probe_id in (
                "py_http_server_roundtrip",
                "py_http_server_async_wait",
                "py_subprocess_timeout_30",
                "py_multiprocessing_spawn_pool",
                "py_threadpoolexecutor",
            ):
                test_file = py_dir / "tests" / f"test_{probe_id}.py"
                self.assertTrue(test_file.is_file(), f"Missing {test_file}")

            javac_log = tmp_path / "javac.jsonl"
            mock_javac = _write_mock_javac(tmp_path / "fake_jdk", log_path=javac_log)
            classes_dir = probe_suite.materialize_and_compile_jvm_probes(
                tmp_path / "java_src",
                tmp_path / "java_classes",
                mock_javac,
            )
            for cls_name in (
                "ProbeJvmChmComputeIfAbsent",
                "ProbeJvmSynchronizedListForEach",
                "ProbeJvmHttpRoundtrip",
                "ProbeJvmHttpAsyncWait",
                "StaleJarIgnoreProbe",
            ):
                self.assertTrue((tmp_path / "java_src" / f"{cls_name}.java").is_file())
                self.assertTrue((classes_dir / f"{cls_name}.class").is_file())

            javac_calls = [json.loads(line) for line in javac_log.read_text().splitlines()]
            self.assertEqual(len(javac_calls), 1)
            self.assertIn("-g", javac_calls[0])

    def test_resolve_python_flags_auto_and_explicit(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fake_repo = Path(tmp) / "repo"
            fake_repo.mkdir()
            # Explicit overrides win
            self.assertEqual(
                probe_suite.resolve_python_flags("/opt/py", None, fake_repo),
                ["--python", "/opt/py"],
            )
            self.assertEqual(
                probe_suite.resolve_python_flags(None, "/opt/venv", fake_repo),
                ["--venv", "/opt/venv"],
            )
            # Example venv auto-detected when present
            venv_py = fake_repo / "examples" / "py-uv-project" / ".venv" / "bin" / "python"
            venv_py.parent.mkdir(parents=True)
            venv_py.write_text("", encoding="utf-8")
            self.assertEqual(
                probe_suite.resolve_python_flags(None, None, fake_repo),
                ["--venv", str(fake_repo / "examples" / "py-uv-project" / ".venv")],
            )

    def test_full_suite_mock_pass_json_and_agent_jar_isolation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            rewind_log = tmp_path / "rewind_calls.jsonl"
            stale_info = tmp_path / "stale_info.json"
            mock_rewind = _write_mock_rewind(
                tmp_path / "rewind",
                log_path=rewind_log,
                stale_check_path=stale_info,
                mode="pass",
            )
            java_home = tmp_path / "fake_jdk"
            _write_mock_javac(java_home)
            mock_py = _write_mock_python(tmp_path / "fake_python")
            fake_jar = tmp_path / "custom-agent.jar"
            fake_jar.write_bytes(b"PK\x03\x04fakejar")

            stdout_buf = io.StringIO()
            with _temp_env({"JAVA_HOME": str(java_home), "REWIND_AGENT_JAR": "/stale/env/jar.jar"}):
                with contextlib.redirect_stdout(stdout_buf):
                    rc = probe_suite.main(
                        [
                            "--suite",
                            "all",
                            "--json",
                            "--rewind-bin",
                            str(mock_rewind),
                            "--agent-jar",
                            str(fake_jar),
                            "--python",
                            str(mock_py),
                            "--jobs",
                            "2",
                        ]
                    )

            self.assertEqual(rc, 0)
            payload = json.loads(stdout_buf.getvalue())
            self.assertEqual(payload["suite"], "all")
            self.assertEqual(payload["total_probes"], 10)
            self.assertEqual(payload["passed_probes"], 10)
            self.assertEqual(payload["failed_probes"], 0)
            self.assertTrue(payload["all_passed"])
            self.assertEqual([p["probe_id"] for p in payload["probes"]], list(EXPECTED_PROBE_IDS))

            # Verify Probe 10 stale-jar isolation: corrupt jars created, no Cargo.toml, no --agent-jar, no REWIND_AGENT_JAR
            stale_data = json.loads(stale_info.read_text(encoding="utf-8"))
            self.assertTrue(stale_data["top_exists"])
            self.assertTrue(stale_data["nested_exists"])
            self.assertFalse(stale_data["cargo_toml_exists"])
            self.assertFalse(stale_data["has_agent_jar_flag"])
            self.assertFalse(stale_data["has_env_agent_jar"])

            # Verify --agent-jar was passed to JVM probes 6-9 ONLY
            calls = [json.loads(line) for line in rewind_log.read_text().splitlines()]
            jvm_checks = [
                c["argv"]
                for c in calls
                if c["argv"][0] == "check" and any("ProbeJvm" in a for a in c["argv"])
            ]
            self.assertGreaterEqual(len(jvm_checks), 4)
            for argv in jvm_checks:
                self.assertIn("--agent-jar", argv)
                self.assertIn(str(fake_jar.resolve()), argv)

            # Verify Probe 2 invoked replay and inspect where at target step
            where_calls = [
                c["argv"]
                for c in calls
                if len(c["argv"]) >= 2 and c["argv"][0] == "inspect" and c["argv"][1] == "where"
            ]
            self.assertEqual(len(where_calls), 1)
            self.assertIn("--step", where_calls[0])
            self.assertEqual(where_calls[0][where_calls[0].index("--step") + 1], "4")

    def _run_suite_expect_failure(
        self,
        *,
        suite: str,
        mode: str,
        failing_probe_id: str,
        extra_tmp_setup=None,
    ) -> dict:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            orphan_file = tmp_path / "orphan_pid.txt"
            mock_rewind = _write_mock_rewind(
                tmp_path / "rewind",
                orphan_pid_out=orphan_file,
                mode=mode,
            )
            java_home = tmp_path / "fake_jdk"
            _write_mock_javac(java_home)
            mock_py = _write_mock_python(tmp_path / "fake_python")

            stdout_buf = io.StringIO()
            try:
                with _temp_env({"JAVA_HOME": str(java_home)}):
                    with contextlib.redirect_stdout(stdout_buf):
                        rc = probe_suite.main(
                            [
                                "--suite",
                                suite,
                                "--json",
                                "--rewind-bin",
                                str(mock_rewind),
                                "--python",
                                str(mock_py),
                                "--jobs",
                                "2",
                            ]
                        )
            finally:
                if orphan_file.is_file():
                    try:
                        pid = int(orphan_file.read_text(encoding="utf-8").strip())
                        os.kill(pid, 9)
                    except (ValueError, ProcessLookupError, OSError):
                        pass

            self.assertEqual(rc, 1)
            payload = json.loads(stdout_buf.getvalue())
            self.assertFalse(payload["all_passed"])
            by_id = {p["probe_id"]: p for p in payload["probes"]}
            self.assertFalse(by_id[failing_probe_id]["passed"], payload)
            return by_id[failing_probe_id]

    def test_probe2_fails_when_deciding_step_is_zero(self) -> None:
        probe = self._run_suite_expect_failure(
            suite="python",
            mode="py_deciding_step_zero",
            failing_probe_id="py_http_server_async_wait",
        )
        self.assertIn("decidingStep=0", probe["error"])

    def test_probe2_fails_when_replay_diverges(self) -> None:
        probe = self._run_suite_expect_failure(
            suite="python",
            mode="replay_diverge",
            failing_probe_id="py_http_server_async_wait",
        )
        self.assertIn("identical=False", probe["error"])

    def test_probe9_fails_when_replay_diverges(self) -> None:
        probe = self._run_suite_expect_failure(
            suite="jvm",
            mode="replay_diverge",
            failing_probe_id="jvm_http_server_async_wait",
        )
        self.assertIn("identical=False", probe["error"])

    def test_probe9_fails_on_rerun_non_replayable_and_step0_text(self) -> None:
        probe_rerun = self._run_suite_expect_failure(
            suite="jvm",
            mode="jvm_rerun_non_replayable",
            failing_probe_id="jvm_http_server_async_wait",
        )
        self.assertIn("non-replayable", probe_rerun["error"])

        probe_text = self._run_suite_expect_failure(
            suite="jvm",
            mode="jvm_step0_text",
            failing_probe_id="jvm_http_server_async_wait",
        )
        self.assertIn("step 0 decides it", probe_text["error"])

    def test_probe4_detects_orphaned_child_pid(self) -> None:
        probe = self._run_suite_expect_failure(
            suite="python",
            mode="orphan_pid",
            failing_probe_id="py_multiprocessing_spawn_pool",
        )
        self.assertIn("orphaned multiprocessing child PIDs", probe["error"])

    def test_invariants_fail_on_harness_error_unmanaged_non_replayable(self) -> None:
        for mode, expected_substr in (
            ("harness_error", "harnessErrors == 0"),
            ("unmanaged_threads", "unmanagedThreadsObserved == 0"),
            ("non_replayable", "replayable is False"),
        ):
            probe = self._run_suite_expect_failure(
                suite="python",
                mode=mode,
                failing_probe_id="py_http_server_roundtrip",
            )
            self.assertIn(expected_substr, probe["error"])

    def test_jobs_validation_and_markdown_output(self) -> None:
        with self.assertRaises(SystemExit):
            probe_suite.main(["--jobs", "0"])

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            mock_rewind = _write_mock_rewind(tmp_path / "rewind", mode="pass")
            java_home = tmp_path / "fake_jdk"
            _write_mock_javac(java_home)
            mock_py = _write_mock_python(tmp_path / "fake_python")
            stdout_buf = io.StringIO()
            with _temp_env({"JAVA_HOME": str(java_home)}):
                with contextlib.redirect_stdout(stdout_buf):
                    rc = probe_suite.main(
                        [
                            "--suite",
                            "jvm",
                            "--rewind-bin",
                            str(mock_rewind),
                            "--python",
                            str(mock_py),
                            "--jobs",
                            "2",
                        ]
                    )
            self.assertEqual(rc, 0)
            text = stdout_buf.getvalue()
            self.assertIn("Rewind Probe Suite (jvm): 5/5 passed", text)
            self.assertIn("| jvm_chm_compute_if_absent | jvm | PASS |", text)

    def test_probe_jvm_http_async_wait_uses_4_iterations(self) -> None:
        source = probe_suite.JVM_PROBE_SOURCES["ProbeJvmHttpAsyncWait"]
        self.assertIn("for (int i = 0; i < 4; i++)", source)
        self.assertNotIn("i < 16", source)

    def test_find_java_env_probes_roots_and_prefers_jdk_versions(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            stub_home = tmp_path / "stub_usr"
            _write_mock_javac(
                stub_home,
                version_output="The operation couldn't be completed. Unable to locate a Java Runtime.",
                version_exit_code=1,
            )

            lib_jvms = tmp_path / "Library" / "Java" / "JavaVirtualMachines"
            gradle_jdks = tmp_path / "gradle" / "jdks"
            homebrew_opt = tmp_path / "homebrew" / "opt"

            _write_mock_javac(
                lib_jvms / "broken.jdk" / "Contents" / "Home",
                version_output="broken",
                version_exit_code=1,
            )
            jdk17 = _write_mock_javac(
                lib_jvms / "jdk-17.jdk" / "Contents" / "Home",
                version_output="javac 17.0.5",
            )
            _write_mock_javac(
                homebrew_opt / "openjdk@25" / "libexec" / "openjdk.jdk" / "Contents" / "Home",
                version_output="javac 25.0.1",
            )
            jdk21 = _write_mock_javac(
                gradle_jdks / "adoptium-21" / "jdk-21.0.4" / "Contents" / "Home",
                version_output="javac 21.0.4",
            )

            base_env = {"PATH": str(stub_home / "bin")}
            roots = (lib_jvms, gradle_jdks, homebrew_opt)

            # JDK 21 preferred over 17 and 25 even when found in a later root / Gradle layout
            javac_bin, java_env = probe_suite.find_java_env(env=base_env, jdk_roots=roots)
            self.assertEqual(javac_bin, jdk21.resolve())
            self.assertEqual(java_env["JAVA_HOME"], str(jdk21.resolve().parent.parent))
            self.assertEqual(
                java_env["PATH"].split(os.pathsep)[0],
                str(jdk21.resolve().parent),
            )

            # Without JDK 21, JDK 17 preferred over 25
            javac_17, _ = probe_suite.find_java_env(env=base_env, jdk_roots=(lib_jvms, homebrew_opt))
            self.assertEqual(javac_17, jdk17.resolve())

            # With no working JDK anywhere, FileNotFoundError is raised
            with self.assertRaises(FileNotFoundError):
                probe_suite.find_java_env(env=base_env, jdk_roots=(tmp_path / "missing",))

    def test_find_javac_binary_fallback_and_jvm_env_propagation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            stub_home = tmp_path / "stub"
            _write_mock_javac(stub_home, version_output="no runtime", version_exit_code=1)

            fake_home = tmp_path / "home"
            jdk_home = (
                fake_home
                / "Library"
                / "Java"
                / "JavaVirtualMachines"
                / "jdk-21.jdk"
                / "Contents"
                / "Home"
            )
            expected_javac = _write_mock_javac(jdk_home, version_output="javac 21.0.4")

            rewind_log = tmp_path / "rewind_calls.jsonl"
            stale_info = tmp_path / "stale_info.json"
            mock_rewind = _write_mock_rewind(
                tmp_path / "rewind",
                log_path=rewind_log,
                stale_check_path=stale_info,
                mode="pass",
            )

            stdout_buf = io.StringIO()
            with _temp_env(
                {
                    "HOME": str(fake_home),
                    "JAVA_HOME": None,
                    "PATH": str(stub_home / "bin"),
                    "REWIND_AGENT_JAR": "/stale/env/jar.jar",
                }
            ):
                self.assertEqual(probe_suite.find_javac_binary(), expected_javac.resolve())
                with contextlib.redirect_stdout(stdout_buf):
                    rc = probe_suite.main(
                        [
                            "--suite",
                            "jvm",
                            "--json",
                            "--rewind-bin",
                            str(mock_rewind),
                            "--jobs",
                            "2",
                        ]
                    )

            self.assertEqual(rc, 0)
            payload = json.loads(stdout_buf.getvalue())
            self.assertTrue(payload["all_passed"])

            calls = [json.loads(line) for line in rewind_log.read_text(encoding="utf-8").splitlines()]
            self.assertGreaterEqual(len(calls), 5)
            resolved_jdk_home = str(jdk_home.resolve())
            resolved_jdk_bin = str((jdk_home / "bin").resolve())
            for call in calls:
                self.assertEqual(call["env_java_home"], resolved_jdk_home)
                self.assertEqual(call["env_path"].split(os.pathsep)[0], resolved_jdk_bin)

            stale_data = json.loads(stale_info.read_text(encoding="utf-8"))
            self.assertFalse(stale_data["has_env_agent_jar"])


if __name__ == "__main__":
    unittest.main()
