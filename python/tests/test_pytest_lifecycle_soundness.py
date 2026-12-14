"""F-PY-03: pytest targets in the worker (per-item budgets, abort cascade, no false passes)."""

import json
import os
import subprocess
import sys
import tempfile
import textwrap
from pathlib import Path

import pytest

from rewindpy import patch, runtime, worker

SRC = str(Path(worker.__file__).resolve().parents[1])
TWO_THREADS = """
import threading
def _two_threads():
    x = [0]
    def w():
        for _ in range(20):
            x[0] += 1
    ts = [threading.Thread(target=w) for _ in range(2)]
    [t.start() for t in ts]
    [t.join() for t in ts]
"""


@pytest.fixture(autouse=True)
def restore_patches():
    installed = patch._PATCHED
    patch.uninstall_patches()
    try:
        yield
    finally:
        patch.uninstall_patches()
        if installed:
            patch.install_patches()


def write(root, name, body):
    path = root / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(textwrap.dedent(body))
    return path


def run_worker(root, target, *, kind="pytest", max_steps=100_000, seed=1, timeout=90):
    """Run `python -m rewindpy.worker` on a temp project; return (result, stdout, run_dir)."""
    run_dir = Path(tempfile.mkdtemp(prefix=f"run-{seed}-", dir=root))  # one fresh dir per worker run
    cfg = {"runId": "r", "runDir": str(run_dir), "target": target, "targetKind": kind,
           "maxSteps": max_steps, "seed": seed, "projectRoot": str(root), "strategy": "pct", "mode": "run"}
    (run_dir / "cfg.json").write_text(json.dumps(cfg))
    env = {**os.environ, "PYTHONPATH": SRC, "PYTEST_DISABLE_PLUGIN_AUTOLOAD": "1"}
    env.pop("PYTEST_ADDOPTS", None)
    proc = subprocess.run(
        [sys.executable, "-m", "rewindpy.worker", str(run_dir / "cfg.json")],
        cwd=root, env=env, capture_output=True, text=True, timeout=timeout, stdin=subprocess.DEVNULL,
    )
    result = json.loads((run_dir / ".worker_result.json").read_text())
    return result, proc.stdout + proc.stderr, run_dir


def test_empty_selection_is_not_a_reached_target(tmp_path):
    write(tmp_path, "tests/test_ok.py", "def test_one():\n    assert True\n")
    # Deselected by -k (pytest exit code 5): empty selection with targetReached=False.
    res_empty, out_empty, _ = run_worker(tmp_path, "tests/test_ok.py -k nomatch")
    assert res_empty["status"] == "pass" and res_empty["targetReached"] is False, (
        res_empty,
        out_empty,
    )
    assert "no tests collected" in res_empty["targetName"], res_empty
    assert res_empty["failure"] is None

    # Nonexistent node ID (pytest exit code 4 / ERROR: not found): never reports status='pass' (OSS-03).
    res_missing, out_missing, _ = run_worker(tmp_path, "tests/test_ok.py::test_missing")
    assert res_missing["status"] == "harness_error" and res_missing["targetReached"] is False, (
        res_missing,
        out_missing,
    )
    assert "no tests collected" in res_missing["targetName"], res_missing
    assert res_missing["failure"] is not None
    assert res_missing["failure"]["kind"] == "harness_error"
    assert "not found" in res_missing["failure"]["message"]


@pytest.mark.parametrize("extra", ["", " -p rewindpy.pytest_plugin"])
def test_all_skipped_and_unawaited_async_are_not_reached(tmp_path, extra):
    write(tmp_path, "tests/test_skips.py", """
        import pytest
        @pytest.mark.skip(reason="skip-reason-xyz")
        def test_a():
            assert False
        @pytest.mark.skip(reason="skip-reason-xyz")
        def test_b():
            assert False
    """)
    write(tmp_path, "tests/test_coro.py", """
        async def test_never_awaited():
            assert False, "body ran"
    """)
    res, out, _ = run_worker(tmp_path, "tests/test_skips.py" + extra)
    assert res["status"] == "pass" and res["targetReached"] is False, out
    assert "all 2 selected tests were skipped" in res["targetName"] and "skip-reason-xyz" in res["targetName"]
    # pytest (no async plugin) skips the coroutine; the installed rewindpy plugin's early mark
    # in pytest_runtest_call must not turn that into a reached target.
    res, out, _ = run_worker(tmp_path, "tests/test_coro.py::test_never_awaited" + extra)
    assert res["status"] == "pass" and res["targetReached"] is False, out
    assert "skipped" in res["targetName"] and "async def" in res["targetName"], res


def test_session_run_drives_coroutine_targets(tmp_path):
    ran = []

    async def ok():
        ran.append("ok")

    async def bad():
        ran.append("bad")
        assert False, "async body assertion"

    res = runtime.RewindSession(run_dir=tmp_path / "ok", seed=1).run(ok)
    assert res.status == "pass" and ran == ["ok"]
    res = runtime.RewindSession(run_dir=tmp_path / "bad", seed=1).run(bad)
    assert res.status == "fail" and ran == ["ok", "bad"], res
    assert "async body assertion" in res.failure.message

    def gen():
        ran.append("gen body")
        yield

    res = runtime.RewindSession(run_dir=tmp_path / "gen", seed=1).run(gen)
    assert res.status == "harness_error" and "generator" in res.failure.message
    assert "gen body" not in ran


def test_without_pytest_runs_coroutine_function(tmp_path, monkeypatch):
    write(tmp_path, "async_mod.py", """
        HITS = []
        async def target():
            HITS.append(1)
            assert False, "async target body"
    """)
    monkeypatch.syspath_prepend(str(tmp_path))
    fn, _ = worker._without_pytest("async_mod.py::target", tmp_path)
    res = runtime.RewindSession(run_dir=tmp_path / "run", seed=1).run(fn)
    assert res.status == "fail" and "async target body" in res.failure.message, res
    assert sys.modules["async_mod"].HITS == [1]


def test_bare_test_module_runs_tests_not_script(tmp_path):
    write(tmp_path, "tests/test_bare.py", """
        def test_ok():
            pass
        def test_fails():
            assert False, "bare module test body ran"
    """)
    res, out, _ = run_worker(tmp_path, "tests/test_bare.py", kind="auto")
    assert res["status"] == "fail", out
    assert "bare module test body ran" in res["failure"]["message"]
    assert res["targetReached"] is True
    # Forced to run as a script, a module that only defines tests is refused, not passed.
    plain = write(tmp_path, "checks.py", "import os\nX = 1\ndef test_x():\n    assert False\nclass TestY:\n    pass\n")
    with pytest.raises(RuntimeError, match="--runner pytest"):
        worker._validate_script(plain)
    write(tmp_path, "main_checks.py", "def test_x():\n    pass\nif __name__ == '__main__':\n    test_x()\n")
    worker._validate_script(tmp_path / "main_checks.py")


def test_items_get_their_own_step_budget(tmp_path):
    write(tmp_path, "tests/test_many.py", TWO_THREADS + """
import pytest
@pytest.mark.parametrize("i", range(60))
def test_item(i):
    _two_threads()
""")
    res, out, run_dir = run_worker(tmp_path, "tests/test_many.py", max_steps=800)
    # About 60 steps per item: no item approaches 800, their sum (~3600) exceeds it.
    assert res["status"] == "pass" and res["targetReached"] is True, (res, out[-2000:])
    assert res["steps"] > 800
    events = [json.loads(line) for line in (run_dir / "events.jsonl").read_text().splitlines()]
    boundaries = [e for e in events if e["op"] == "pytest.item"]
    assert len(boundaries) == 60 and boundaries[0]["res"] == "tests/test_many.py::test_item[0]"
    steps = [e["step"] for e in events]
    assert steps == sorted(steps)  # the trace step stays monotonic across items


def test_item_exceeding_its_budget_fails_and_stops_the_session(tmp_path):
    marks = tmp_path / "marks"
    write(tmp_path, "tests/test_budget.py", TWO_THREADS + f"""
import threading
MARKS = {str(marks)!r}
def test_a_small():
    _two_threads()
def test_b_spins():
    x = [0]
    def w():
        while True:
            x[0] += 1
    threading.Thread(target=w, daemon=True).start()
    while True:
        x[0] += 1
def test_c_after():
    open(MARKS, "a").write("c ran")
""")
    res, out, _ = run_worker(tmp_path, "tests/test_budget.py", max_steps=1500)
    # kind: "timeout", or the typed "step_budget_exhausted" (CORE campaign) where available.
    assert res["status"] == "timeout", out[-2000:]
    assert res["failure"]["kind"] in ("timeout", "step_budget_exhausted"), res
    assert res["failure"]["message"].startswith("Exceeded maxSteps (1500)")
    assert "tests/test_budget.py::test_b_spins" in res["failure"]["message"]
    assert not marks.exists(), "an item after the aborted one ran"


def test_abort_does_not_cascade_into_teardown_or_later_items(tmp_path):
    marks = tmp_path / "marks"
    write(tmp_path, "tests/test_three.py", f"""
import logging, queue, threading, time
import pytest
MARKS = {str(marks)!r}
def mark(s):
    with open(MARKS, "a") as f:
        f.write(s + "\\n")
@pytest.fixture
def res():
    lock, cond, q, ev = threading.Lock(), threading.Condition(), queue.Queue(), threading.Event()
    yield
    with lock:
        pass
    with cond:
        cond.notify_all()
    q.put(1)
    q.get(timeout=1)
    ev.set()
    ev.wait(1)
    logging.getLogger("t").warning("teardown")
    t = threading.Thread(target=lambda: None)
    t.start()
    t.join()
    mark("teardown done")
def test_a_ok():
    pass
@pytest.mark.parametrize("cap", ["capsys", "capfd"])
def test_b_spin(res, cap, request):
    request.getfixturevalue(cap)
    print("printed-before-abort")
    x = [0]
    def w():
        while True:
            x[0] += 1
    threading.Thread(target=w, daemon=True).start()
    while True:
        x[0] += 1
def test_c_sentinel():
    mark("sentinel")
""")
    res, out, _ = run_worker(tmp_path, "tests/test_three.py", max_steps=2000, timeout=60)
    # Exactly one terminal result: the original max-steps abort, not the secondary pytest exit code.
    assert res["status"] == "timeout", out[-3000:]
    assert res["failure"]["message"].startswith("Exceeded maxSteps (2000)")
    assert "test_b_spin[capsys]" in res["failure"]["message"]
    assert "pytest exited with code" not in json.dumps(res)
    assert marks.read_text().splitlines() == ["teardown done"]  # native cleanup ran; no sentinel
    assert "printed-before-abort" in out
    assert "test_b_spin[capfd]" not in out.split("short test summary")[0].split("FAILURES")[0]


def test_capture_is_restored_after_abort(tmp_path):
    write(tmp_path, "tests/test_cap.py", """
import threading
def test_spin(capfd):
    x = [0]
    def w():
        while True:
            x[0] += 1
    threading.Thread(target=w, daemon=True).start()
    while True:
        x[0] += 1
""")
    script = textwrap.dedent(f"""
        import os, sys
        from pathlib import Path
        from rewindpy import worker
        from rewindpy.protocol import read_worker_config
        out, err, before = sys.stdout, sys.stderr, [os.fstat(fd) for fd in (1, 2)]
        res = worker.execute_worker_config(read_worker_config(sys.argv[1]))
        after = [os.fstat(fd) for fd in (1, 2)]
        assert sys.stdout is out and sys.stderr is err, (sys.stdout, sys.stderr)
        assert [(s.st_dev, s.st_ino) for s in before] == [(s.st_dev, s.st_ino) for s in after]
        print("RESTORED", res.status)
    """)
    run_dir = tmp_path / "run"
    run_dir.mkdir()
    cfg = {"runId": "r", "runDir": str(run_dir), "target": "tests/test_cap.py", "targetKind": "pytest",
           "maxSteps": 1500, "seed": 1, "projectRoot": str(tmp_path), "strategy": "pct", "mode": "run"}
    (run_dir / "cfg.json").write_text(json.dumps(cfg))
    proc = subprocess.run(
        [sys.executable, "-c", script, str(run_dir / "cfg.json")], cwd=tmp_path, capture_output=True,
        text=True, timeout=60, stdin=subprocess.DEVNULL,
        env={**os.environ, "PYTHONPATH": SRC, "PYTEST_DISABLE_PLUGIN_AUTOLOAD": "1"},
    )
    assert "RESTORED timeout" in proc.stdout, proc.stdout[-2000:] + proc.stderr[-2000:]


def test_multi_item_event_hash_is_deterministic(tmp_path):
    write(tmp_path, "tests/test_det.py", TWO_THREADS + """
def test_a():
    _two_threads()
def test_b():
    _two_threads()
def test_c():
    _two_threads()
""")
    hashes = set()
    for _ in range(2):
        res, out, run_dir = run_worker(tmp_path, "tests/test_det.py", seed=7)
        assert res["status"] == "pass", out
        hashes.add(res["eventHash"])
        events = (run_dir / "events.jsonl").read_text()
        assert events.count('"op":"pytest.item"') == 3
    assert len(hashes) == 1
