#!/usr/bin/env python3
"""Reproducible concurrency bug detection scoreboard for Rewind.

Materializes a temporary uv/pytest project containing 9 curated buggy + fixed
concurrency test pairs, runs ``rewind check --json`` against each variant,
and reports a Markdown table plus a JSON summary.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import textwrap
import time
from typing import Any, Sequence


@dataclass(frozen=True)
class BenchmarkCase:
    """Definition of a single buggy/fixed concurrency benchmark category."""

    category: str
    description: str
    imports: tuple[str, ...]
    extra_cli_args: tuple[str, ...]
    buggy_body: str
    fixed_body: str


BENCHMARK_CASES: tuple[BenchmarkCase, ...] = (
    BenchmarkCase(
        category="data_race",
        description="Unsynchronized read-modify-write across threads vs Lock",
        imports=("import threading",),
        extra_cli_args=(),
        buggy_body=textwrap.dedent(
            """\
            def test_buggy() -> None:
                state = {"count": 0}

                def worker() -> None:
                    for _ in range(10):
                        current = state["count"]
                        state["count"] = current + 1

                t1 = threading.Thread(target=worker)
                t2 = threading.Thread(target=worker)
                t1.start()
                t2.start()
                t1.join()
                t2.join()

                assert state["count"] == 20, f"Lost update: expected 20, got {state['count']}"
            """
        ),
        fixed_body=textwrap.dedent(
            """\
            def test_fixed() -> None:
                state = {"count": 0}
                lock = threading.Lock()

                def worker() -> None:
                    for _ in range(10):
                        with lock:
                            current = state["count"]
                            state["count"] = current + 1

                t1 = threading.Thread(target=worker)
                t2 = threading.Thread(target=worker)
                t1.start()
                t2.start()
                t1.join()
                t2.join()

                assert state["count"] == 20
            """
        ),
    ),
    BenchmarkCase(
        category="one_line_increment",
        description="Single-line c.n += 1 without lock (default shared-op preemption) vs Lock",
        imports=("import threading",),
        extra_cli_args=(),
        buggy_body=textwrap.dedent(
            """\
            class _Counter:
                def __init__(self) -> None:
                    self.n = 0


            def test_buggy() -> None:
                c = _Counter()

                def worker() -> None:
                    for _ in range(10):
                        c.n += 1

                t1 = threading.Thread(target=worker)
                t2 = threading.Thread(target=worker)
                t1.start()
                t2.start()
                t1.join()
                t2.join()

                assert c.n == 20, f"Single-line increment lost update: expected 20, got {c.n}"
            """
        ),
        fixed_body=textwrap.dedent(
            """\
            class _LockedCounter:
                def __init__(self) -> None:
                    self.n = 0
                    self.lock = threading.Lock()


            def test_fixed() -> None:
                c = _LockedCounter()

                def worker() -> None:
                    for _ in range(10):
                        with c.lock:
                            c.n += 1

                t1 = threading.Thread(target=worker)
                t2 = threading.Thread(target=worker)
                t1.start()
                t2.start()
                t1.join()
                t2.join()

                assert c.n == 20
            """
        ),
    ),
    BenchmarkCase(
        category="lost_wakeup",
        description="Condition.notify() fired before waiter waits without state flag vs while-flag",
        imports=("import threading",),
        extra_cli_args=(),
        buggy_body=textwrap.dedent(
            """\
            def test_buggy() -> None:
                cond = threading.Condition()

                def notifier() -> None:
                    with cond:
                        cond.notify()

                t = threading.Thread(target=notifier)
                t.start()
                with cond:
                    cond.wait()
                t.join()
            """
        ),
        fixed_body=textwrap.dedent(
            """\
            def test_fixed() -> None:
                cond = threading.Condition()
                ready = False

                def notifier() -> None:
                    nonlocal ready
                    with cond:
                        ready = True
                        cond.notify_all()

                t = threading.Thread(target=notifier)
                t.start()
                with cond:
                    while not ready:
                        cond.wait()
                t.join()

                assert ready
            """
        ),
    ),
    BenchmarkCase(
        category="deadlock",
        description="AB-BA lock ordering inversion vs canonical lock acquisition order",
        imports=("import threading",),
        extra_cli_args=(),
        buggy_body=textwrap.dedent(
            """\
            def test_buggy() -> None:
                lock_a = threading.Lock()
                lock_b = threading.Lock()
                totals = {"a": 0, "b": 0}

                def worker_ab() -> None:
                    for _ in range(5):
                        with lock_a:
                            with lock_b:
                                totals["a"] += 1
                                totals["b"] += 1

                def worker_ba() -> None:
                    for _ in range(5):
                        with lock_b:
                            with lock_a:
                                totals["a"] += 1
                                totals["b"] += 1

                t1 = threading.Thread(target=worker_ab)
                t2 = threading.Thread(target=worker_ba)
                t1.start()
                t2.start()
                t1.join()
                t2.join()

                assert totals["a"] == 10 and totals["b"] == 10
            """
        ),
        fixed_body=textwrap.dedent(
            """\
            def test_fixed() -> None:
                lock_a = threading.Lock()
                lock_b = threading.Lock()
                totals = {"a": 0, "b": 0}

                def worker() -> None:
                    for _ in range(5):
                        with lock_a:
                            with lock_b:
                                totals["a"] += 1
                                totals["b"] += 1

                t1 = threading.Thread(target=worker)
                t2 = threading.Thread(target=worker)
                t1.start()
                t2.start()
                t1.join()
                t2.join()

                assert totals["a"] == 10 and totals["b"] == 10
            """
        ),
    ),
    BenchmarkCase(
        category="check_then_act",
        description="TOCTOU check-then-act on shared dict vs Lock-guarded check+insert",
        imports=("import threading",),
        extra_cli_args=(),
        buggy_body=textwrap.dedent(
            """\
            def test_buggy() -> None:
                cache: dict[str, str] = {}
                computations: list[str] = []

                def worker() -> None:
                    for key in ("k0", "k1", "k2", "k3", "k4"):
                        if key not in cache:
                            value = f"computed:{key}"
                            computations.append(key)
                            cache[key] = value

                t1 = threading.Thread(target=worker)
                t2 = threading.Thread(target=worker)
                t1.start()
                t2.start()
                t1.join()
                t2.join()

                assert len(computations) == 5, f"Duplicate TOCTOU computations: {computations}"
            """
        ),
        fixed_body=textwrap.dedent(
            """\
            def test_fixed() -> None:
                cache: dict[str, str] = {}
                computations: list[str] = []
                lock = threading.Lock()

                def worker() -> None:
                    for key in ("k0", "k1", "k2", "k3", "k4"):
                        with lock:
                            if key not in cache:
                                value = f"computed:{key}"
                                computations.append(key)
                                cache[key] = value

                t1 = threading.Thread(target=worker)
                t2 = threading.Thread(target=worker)
                t1.start()
                t2.start()
                t1.join()
                t2.join()

                assert len(computations) == 5
            """
        ),
    ),
    BenchmarkCase(
        category="stale_read",
        description="Reader observes torn/stale multi-field state vs atomic locked read+write",
        imports=("import threading",),
        extra_cli_args=("--stale-reads",),
        buggy_body=textwrap.dedent(
            """\
            def test_buggy() -> None:
                record = {"x": 0, "y": 0}
                mismatch = False

                def writer() -> None:
                    for i in range(1, 15):
                        record["x"] = i
                        record["y"] = i

                def reader() -> None:
                    nonlocal mismatch
                    for _ in range(15):
                        x = record["x"]
                        y = record["y"]
                        if x != y:
                            mismatch = True
                            break

                w = threading.Thread(target=writer)
                r = threading.Thread(target=reader)
                w.start()
                r.start()
                w.join()
                r.join()

                assert not mismatch, "Reader observed stale/torn multi-field state (x != y)"
            """
        ),
        fixed_body=textwrap.dedent(
            """\
            def test_fixed() -> None:
                record = {"x": 0, "y": 0}
                lock = threading.Lock()
                mismatch = False

                def writer() -> None:
                    for i in range(1, 15):
                        with lock:
                            record["x"] = i
                            record["y"] = i

                def reader() -> None:
                    nonlocal mismatch
                    for _ in range(15):
                        with lock:
                            x = record["x"]
                            y = record["y"]
                        if x != y:
                            mismatch = True
                            break

                w = threading.Thread(target=writer)
                r = threading.Thread(target=reader)
                w.start()
                r.start()
                w.join()
                r.join()

                assert not mismatch
            """
        ),
    ),
    BenchmarkCase(
        category="spurious_wakeup",
        description="Condition wait guarded by 'if not ready' vs 'while not ready'",
        imports=("import threading",),
        extra_cli_args=("--spurious-wakeups",),
        buggy_body=textwrap.dedent(
            """\
            def test_buggy() -> None:
                cond = threading.Condition()
                ready = False

                def notifier() -> None:
                    nonlocal ready
                    for _ in range(4):
                        pass
                    with cond:
                        ready = True
                        cond.notify_all()

                t = threading.Thread(target=notifier)
                t.start()
                with cond:
                    if not ready:
                        cond.wait()
                    assert ready, "Spurious wakeup bypassed if-guarded condition check"
                t.join()
            """
        ),
        fixed_body=textwrap.dedent(
            """\
            def test_fixed() -> None:
                cond = threading.Condition()
                ready = False

                def notifier() -> None:
                    nonlocal ready
                    for _ in range(4):
                        pass
                    with cond:
                        ready = True
                        cond.notify_all()

                t = threading.Thread(target=notifier)
                t.start()
                with cond:
                    while not ready:
                        cond.wait()
                    assert ready
                t.join()
            """
        ),
    ),
    BenchmarkCase(
        category="timer_step_cost_margin",
        description="Fragile virtual-clock sleep deadline under --step-cost-ns vs thread.join()",
        imports=("import threading", "import time"),
        extra_cli_args=("--step-cost-ns", "1000000"),
        buggy_body=textwrap.dedent(
            """\
            def test_buggy() -> None:
                done = {"ok": False, "steps": 0}

                def worker() -> None:
                    for _ in range(20):
                        done["steps"] += 1
                    done["ok"] = True

                t = threading.Thread(target=worker)
                t.start()
                time.sleep(0.005)

                assert done["ok"], "Worker missed tight 5ms virtual-clock deadline under step cost"
                t.join()
            """
        ),
        fixed_body=textwrap.dedent(
            """\
            def test_fixed() -> None:
                done = {"ok": False, "steps": 0}

                def worker() -> None:
                    for _ in range(20):
                        done["steps"] += 1
                    done["ok"] = True

                t = threading.Thread(target=worker)
                t.start()
                t.join()

                assert done["ok"]
            """
        ),
    ),
    BenchmarkCase(
        category="collection_order_flake",
        description="Relies on unordered set iteration order vs deterministic sorted()",
        imports=(),
        extra_cli_args=("--collection-shuffle",),
        buggy_body=textwrap.dedent(
            """\
            def test_buggy() -> None:
                expected = ["alpha", "beta", "delta", "epsilon", "gamma"]
                items = set(expected)
                assert list(items) == expected, f"Unordered set iteration drifted: {list(items)}"
            """
        ),
        fixed_body=textwrap.dedent(
            """\
            def test_fixed() -> None:
                expected = ["alpha", "beta", "delta", "epsilon", "gamma"]
                items = set(expected)
                assert sorted(items) == expected
            """
        ),
    ),
)

CASE_BY_CATEGORY: dict[str, BenchmarkCase] = {c.category: c for c in BENCHMARK_CASES}


@dataclass(frozen=True)
class CheckOutcomeSummary:
    """Parsed metrics from a single ``rewind check --json`` invocation."""

    passed: int
    failed: int
    total_schedules: int
    distinct_schedules: int | None
    seeds_to_first_fail: int | None
    exit_code: int
    error: str | None = None


@dataclass(frozen=True)
class CategoryResult:
    """Combined scoreboard metrics for one benchmark category."""

    category: str
    buggy_detected: bool
    seeds_to_first_fail: int | None
    fixed_false_positives: int
    buggy_passed: int
    buggy_failed: int
    buggy_total_schedules: int
    buggy_distinct_schedules: int | None
    fixed_passed: int
    fixed_failed: int
    fixed_total_schedules: int
    fixed_distinct_schedules: int | None
    duration_s: float
    error: str | None = None


def default_repo_root() -> Path:
    """Locate repository root relative to ``benchmarks/scoreboard.py``."""
    return Path(__file__).resolve().parent.parent


def find_rewind_binary(explicit: str | None, repo_root: Path | None = None) -> Path:
    """Find the ``rewind`` CLI executable."""
    if explicit:
        cand = Path(explicit).expanduser()
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand.resolve()
        raise FileNotFoundError(f"Specified --rewind-bin is not executable: {explicit}")

    root = repo_root or default_repo_root()
    candidates = (
        root / "target" / "debug" / "rewind",
        root / "target" / "release" / "rewind",
        root / "bazel-bin" / "crates" / "rewind-cli" / "rewind",
    )
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand.resolve()

    from_path = shutil.which("rewind")
    if from_path:
        return Path(from_path).resolve()

    raise FileNotFoundError(
        "Could not locate 'rewind' binary (checked target/debug/rewind, target/release/rewind, "
        "bazel-bin/crates/rewind-cli/rewind, and PATH). Build it or pass --rewind-bin."
    )


def resolve_python_flags(
    python_arg: str | None,
    venv_arg: str | None,
    repo_root: Path,
) -> list[str]:
    """Build optional ``--python`` / ``--venv`` flags for ``rewind check``."""
    flags: list[str] = []
    if python_arg:
        flags.extend(["--python", str(Path(python_arg).expanduser())])
    if venv_arg:
        flags.extend(["--venv", str(Path(venv_arg).expanduser())])
    if flags:
        return flags

    example_venv = repo_root / "examples" / "py-uv-project" / ".venv"
    if (example_venv / "bin" / "python").is_file() or (example_venv / "Scripts" / "python.exe").is_file():
        return ["--venv", str(example_venv)]

    if importlib.util.find_spec("pytest") is not None:
        return ["--python", sys.executable]

    return []


def select_cases(categories_arg: str | None) -> list[BenchmarkCase]:
    """Return benchmark cases filtered by an optional comma-separated category list."""
    if not categories_arg:
        return list(BENCHMARK_CASES)

    selected: list[BenchmarkCase] = []
    seen: set[str] = set()
    for raw in categories_arg.split(","):
        name = raw.strip()
        if not name:
            continue
        if name not in CASE_BY_CATEGORY:
            valid = ", ".join(c.category for c in BENCHMARK_CASES)
            raise ValueError(f"Unknown category {name!r}; expected one of: {valid}")
        if name not in seen:
            seen.add(name)
            selected.append(CASE_BY_CATEGORY[name])
    if not selected:
        raise ValueError("--categories produced an empty selection")
    return selected


def render_test_module(case: BenchmarkCase) -> str:
    """Render the Python pytest file for a single benchmark category."""
    lines = [
        f'"""Concurrency scoreboard benchmark: {case.category} — {case.description}."""',
        "",
        "from __future__ import annotations",
        "",
    ]
    if case.imports:
        lines.extend(case.imports)
        lines.extend(["", ""])
    else:
        lines.append("")

    lines.append(case.buggy_body.rstrip())
    lines.extend(["", ""])
    lines.append(case.fixed_body.rstrip())
    lines.append("")
    return "\n".join(lines)


def materialize_project(
    project_dir: Path,
    cases: Sequence[BenchmarkCase],
    repo_root: Path | None = None,
) -> Path:
    """Create a temporary uv/pytest project with all benchmark test files."""
    project_dir.mkdir(parents=True, exist_ok=True)
    tests_dir = project_dir / "tests"
    tests_dir.mkdir(parents=True, exist_ok=True)

    root = repo_root or default_repo_root()
    py_pkg_dir = root / "python"

    pyproject_lines = [
        "[project]",
        'name = "rewind-scoreboard-suite"',
        'version = "0.1.0"',
        'requires-python = ">=3.12,<3.14"',
        "dependencies = [",
    ]
    if (py_pkg_dir / "pyproject.toml").is_file():
        pyproject_lines.append('    "rewindpy",')
    pyproject_lines.extend(
        [
            "]",
            "",
            "[dependency-groups]",
            "dev = [",
            '    "pytest>=8.0",',
            "]",
            "",
        ]
    )
    if (py_pkg_dir / "pyproject.toml").is_file():
        pyproject_lines.extend(
            [
                "[tool.uv.sources]",
                f'rewindpy = {{ path = "{py_pkg_dir.as_posix()}", editable = true }}',
                "",
            ]
        )

    # Intentionally omit preempt_on so Rewind exercises its default (shared-op).
    pyproject_lines.extend(
        [
            "[tool.rewindpy]",
            'runner = "pytest"',
            "",
            "[tool.pytest.ini_options]",
            'testpaths = ["tests"]',
            'pythonpath = ["."]',
            "",
        ]
    )

    (project_dir / "pyproject.toml").write_text("\n".join(pyproject_lines), encoding="utf-8")

    for case in cases:
        test_file = tests_dir / f"test_{case.category}.py"
        test_file.write_text(render_test_module(case), encoding="utf-8")

    return project_dir


def compute_seeds_to_first_fail(data: dict[str, Any]) -> int | None:
    """Compute 1-based schedule count until the first failing seed (0-based seeds)."""
    failed = int(data.get("failed", 0))
    if failed <= 0:
        return None

    candidate_seeds: list[int] = []
    first_failure = data.get("firstFailure")
    if isinstance(first_failure, dict) and first_failure.get("seed") is not None:
        candidate_seeds.append(int(first_failure["seed"]))

    failed_runs = data.get("failedRuns")
    if isinstance(failed_runs, list):
        for rec in failed_runs:
            if isinstance(rec, dict) and rec.get("seed") is not None:
                candidate_seeds.append(int(rec["seed"]))

    if candidate_seeds:
        return min(candidate_seeds) + 1
    return 1


def parse_check_json_payload(stdout: str, exit_code: int) -> CheckOutcomeSummary:
    """Parse ``rewind check --json`` stdout into a ``CheckOutcomeSummary``."""
    raw = stdout.strip()
    if not raw:
        return CheckOutcomeSummary(
            passed=0,
            failed=0,
            total_schedules=0,
            distinct_schedules=None,
            seeds_to_first_fail=None,
            exit_code=exit_code,
            error=f"empty JSON output (exit={exit_code})",
        )

    data = json.loads(raw)
    passed = int(data.get("passed", 0))
    failed = int(data.get("failed", 0))
    total_schedules = int(data.get("totalSchedules", passed + failed))
    raw_distinct = data.get("distinctSchedules")
    distinct_schedules = int(raw_distinct) if raw_distinct is not None else None
    seeds_to_first_fail = compute_seeds_to_first_fail(data)

    return CheckOutcomeSummary(
        passed=passed,
        failed=failed,
        total_schedules=total_schedules,
        distinct_schedules=distinct_schedules,
        seeds_to_first_fail=seeds_to_first_fail,
        exit_code=exit_code,
    )


def run_check_variant(
    *,
    rewind_bin: Path,
    project_dir: Path,
    store_dir: Path,
    target: str,
    seeds: int,
    jobs: int,
    extra_cli_args: Sequence[str],
    python_flags: Sequence[str],
) -> CheckOutcomeSummary:
    """Execute ``rewind check --json`` for one target and parse its JSON result."""
    cmd: list[str] = [
        str(rewind_bin),
        "check",
        "--no-cache",
        "--store",
        str(store_dir),
        "--seeds",
        str(seeds),
        "--jobs",
        str(jobs),
        "--json",
        *python_flags,
        *extra_cli_args,
        target,
    ]
    proc = subprocess.run(
        cmd,
        cwd=str(project_dir),
        capture_output=True,
        text=True,
        check=False,
    )
    try:
        summary = parse_check_json_payload(proc.stdout, proc.returncode)
    except json.JSONDecodeError as exc:
        err_detail = proc.stderr.strip() or proc.stdout.strip() or str(exc)
        return CheckOutcomeSummary(
            passed=0,
            failed=0,
            total_schedules=0,
            distinct_schedules=None,
            seeds_to_first_fail=None,
            exit_code=proc.returncode,
            error=f"invalid JSON output (exit={proc.returncode}): {err_detail}",
        )
    if summary.error and proc.stderr.strip():
        return CheckOutcomeSummary(
            passed=summary.passed,
            failed=summary.failed,
            total_schedules=summary.total_schedules,
            distinct_schedules=summary.distinct_schedules,
            seeds_to_first_fail=summary.seeds_to_first_fail,
            exit_code=summary.exit_code,
            error=f"{summary.error}: {proc.stderr.strip()}",
        )
    return summary


def run_category(
    *,
    case: BenchmarkCase,
    rewind_bin: Path,
    project_dir: Path,
    store_root: Path,
    seeds: int,
    jobs: int,
    python_flags: Sequence[str],
) -> CategoryResult:
    """Run both buggy and fixed variants for a benchmark category."""
    t0 = time.monotonic()
    test_rel = f"tests/test_{case.category}.py"

    buggy = run_check_variant(
        rewind_bin=rewind_bin,
        project_dir=project_dir,
        store_dir=store_root / f"{case.category}-buggy",
        target=f"{test_rel}::test_buggy",
        seeds=seeds,
        jobs=jobs,
        extra_cli_args=case.extra_cli_args,
        python_flags=python_flags,
    )
    fixed = run_check_variant(
        rewind_bin=rewind_bin,
        project_dir=project_dir,
        store_dir=store_root / f"{case.category}-fixed",
        target=f"{test_rel}::test_fixed",
        seeds=seeds,
        jobs=jobs,
        extra_cli_args=case.extra_cli_args,
        python_flags=python_flags,
    )
    duration_s = round(time.monotonic() - t0, 3)

    errors = [msg for msg in (buggy.error, fixed.error) if msg]
    error_str = "; ".join(errors) if errors else None

    return CategoryResult(
        category=case.category,
        buggy_detected=(buggy.error is None and buggy.failed > 0),
        seeds_to_first_fail=buggy.seeds_to_first_fail if buggy.error is None else None,
        fixed_false_positives=fixed.failed,
        buggy_passed=buggy.passed,
        buggy_failed=buggy.failed,
        buggy_total_schedules=buggy.total_schedules,
        buggy_distinct_schedules=buggy.distinct_schedules,
        fixed_passed=fixed.passed,
        fixed_failed=fixed.failed,
        fixed_total_schedules=fixed.total_schedules,
        fixed_distinct_schedules=fixed.distinct_schedules,
        duration_s=duration_s,
        error=error_str,
    )


def format_markdown_table(results: Sequence[CategoryResult]) -> str:
    """Format scoreboard results as a Markdown table."""
    headers = (
        "Category",
        "Buggy Detected",
        "Seeds to 1st Fail",
        "Fixed False Positives",
        "Buggy Distinct Schedules",
        "Fixed Distinct Schedules",
        "Duration (s)",
    )
    lines = [
        "| " + " | ".join(headers) + " |",
        "| " + " | ".join("---" for _ in headers) + " |",
    ]
    for row in results:
        detected = "yes" if row.buggy_detected else "no"
        if row.error:
            compact_err = " ".join(row.error.split())
            if len(compact_err) > 80:
                compact_err = compact_err[:77] + "..."
            compact_err = compact_err.replace("|", "\\|")
            detected = f"err ({compact_err})"
        first_fail = str(row.seeds_to_first_fail) if row.seeds_to_first_fail is not None else "-"
        b_dist = str(row.buggy_distinct_schedules) if row.buggy_distinct_schedules is not None else "-"
        f_dist = str(row.fixed_distinct_schedules) if row.fixed_distinct_schedules is not None else "-"
        lines.append(
            f"| {row.category} | {detected} | {first_fail} | {row.fixed_false_positives} "
            f"| {b_dist} | {f_dist} | {row.duration_s:.3f} |"
        )
    return "\n".join(lines)


def build_json_summary(
    results: Sequence[CategoryResult],
    *,
    seeds: int,
    jobs: int,
    rewind_bin: str,
) -> dict[str, Any]:
    """Build machine-readable JSON summary dictionary."""
    entries: list[dict[str, Any]] = []
    for row in results:
        entry: dict[str, Any] = {
            "category": row.category,
            "buggy_detected": row.buggy_detected,
            "seeds_to_first_fail": row.seeds_to_first_fail,
            "fixed_false_positives": row.fixed_false_positives,
            "buggy_passed": row.buggy_passed,
            "buggy_failed": row.buggy_failed,
            "buggy_total_schedules": row.buggy_total_schedules,
            "buggy_distinct_schedules": row.buggy_distinct_schedules,
            "fixed_passed": row.fixed_passed,
            "fixed_failed": row.fixed_failed,
            "fixed_total_schedules": row.fixed_total_schedules,
            "fixed_distinct_schedules": row.fixed_distinct_schedules,
            "duration_s": row.duration_s,
        }
        if row.error is not None:
            entry["error"] = row.error
        entries.append(entry)

    return {
        "rewind_bin": rewind_bin,
        "seeds": seeds,
        "jobs": jobs,
        "total_categories": len(results),
        "buggy_detected_count": sum(1 for r in results if r.buggy_detected),
        "total_fixed_false_positives": sum(r.fixed_false_positives for r in results),
        "results": entries,
    }


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    """Parse CLI arguments for the concurrency scoreboard."""
    parser = argparse.ArgumentParser(
        description="Run Rewind's curated 9-category concurrency detection scoreboard."
    )
    parser.add_argument(
        "--rewind-bin",
        default=None,
        help="Path to the rewind CLI binary (auto-detected if omitted).",
    )
    parser.add_argument(
        "--seeds",
        type=int,
        default=20,
        help="Number of deterministic schedules per variant (default: 20).",
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=2,
        help="Parallel worker jobs passed to rewind check (default: 2).",
    )
    parser.add_argument(
        "--python",
        default=None,
        help="Optional Python executable path passed through to rewind check.",
    )
    parser.add_argument(
        "--venv",
        default=None,
        help="Optional virtualenv path passed through to rewind check.",
    )
    parser.add_argument(
        "--categories",
        default=None,
        help="Optional comma-separated list of benchmark categories to run.",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="Exit non-zero if any buggy case is missed, any fixed case has false positives, or any error occurs.",
    )
    parser.add_argument(
        "--json-out",
        default=None,
        help="Optional path to write the JSON summary report.",
    )
    parser.add_argument(
        "--markdown-out",
        default=None,
        help="Optional path to write the Markdown table report.",
    )
    parser.add_argument(
        "--keep-temp",
        action="store_true",
        help="Preserve the materialized temporary uv/pytest project directory.",
    )
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    """Run the scoreboard CLI."""
    args = parse_args(argv)
    if args.seeds <= 0:
        raise SystemExit("--seeds must be >= 1")
    if args.jobs <= 0:
        raise SystemExit("--jobs must be >= 1")

    repo_root = default_repo_root()
    cases = select_cases(args.categories)
    rewind_bin = find_rewind_binary(args.rewind_bin, repo_root=repo_root)
    python_flags = resolve_python_flags(args.python, args.venv, repo_root=repo_root)

    tmp_dir = Path(tempfile.mkdtemp(prefix="rewind-scoreboard-"))
    try:
        project_dir = materialize_project(tmp_dir / "suite", cases, repo_root=repo_root)
        store_root = tmp_dir / "stores"
        store_root.mkdir(parents=True, exist_ok=True)

        results = [
            run_category(
                case=case,
                rewind_bin=rewind_bin,
                project_dir=project_dir,
                store_root=store_root,
                seeds=args.seeds,
                jobs=args.jobs,
                python_flags=python_flags,
            )
            for case in cases
        ]
    finally:
        if args.keep_temp:
            print(f"[scoreboard] Kept temp project at: {tmp_dir}", file=sys.stderr)
        else:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    markdown = format_markdown_table(results)
    summary = build_json_summary(
        results,
        seeds=args.seeds,
        jobs=args.jobs,
        rewind_bin=str(rewind_bin),
    )
    json_text = json.dumps(summary, indent=2)

    if args.markdown_out:
        out_md = Path(args.markdown_out)
        out_md.parent.mkdir(parents=True, exist_ok=True)
        out_md.write_text(markdown + "\n", encoding="utf-8")

    if args.json_out:
        out_json = Path(args.json_out)
        out_json.parent.mkdir(parents=True, exist_ok=True)
        out_json.write_text(json_text + "\n", encoding="utf-8")

    print(markdown)
    print()
    print(json_text)

    if args.strict:
        has_problem = any(
            (not r.buggy_detected) or r.fixed_false_positives > 0 or r.error is not None
            for r in results
        )
        return 1 if has_problem else 0
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
