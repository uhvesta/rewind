"""Regression tests for F-PY-30, F-PY-31, F-PY-32, F-PY-33, F-PREEMPT-60, and F-PREEMPT-61."""

from __future__ import annotations

import asyncio
import concurrent.futures
import glob
import json
import locale
import math
import os
from pathlib import Path
import sys
import threading
import time
import types
from typing import Any

import pytest

from rewindpy import _orig, bootstrap, patch
from rewindpy.bootstrap import deactivate, get_active_bootstrap
from rewindpy.capsule_v2 import set_active_capsule_recorder
from rewindpy.detectors_sota import (
    LocaleChaosController,
    SotaRuntimeConfig,
    TimezoneChaosController,
    get_active_wire_controller,
    set_sota_config,
)
from rewindpy.runtime import RewindSession

_TESTS_DIR = Path(__file__).resolve().parent
_REWINDPY_PKG_DIR = Path(bootstrap.__file__).resolve().parent


@pytest.fixture(autouse=True)
def _isolate_rewind_state():
    installed = patch._PATCHED
    patch.uninstall_patches()
    set_active_capsule_recorder(None)
    get_active_wire_controller().clear()
    set_sota_config(SotaRuntimeConfig())
    try:
        yield
    finally:
        try:
            if get_active_bootstrap() is not None:
                deactivate()
        finally:
            set_active_capsule_recorder(None)
            get_active_wire_controller().clear()
            set_sota_config(SotaRuntimeConfig())
            patch.uninstall_patches()
            if installed:
                patch.install_patches()


def _session(path: Path, **options: Any) -> RewindSession:
    options.setdefault("suppress_exceptions", False)
    options.setdefault("include_paths", [_TESTS_DIR])
    return RewindSession(run_dir=path, **options)


def _read_events(run_dir: Path) -> list[dict[str, Any]]:
    events_path = run_dir / "events.jsonl"
    if not events_path.is_file():
        return []
    return [
        json.loads(line)
        for line in events_path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


# ---------------------------------------------------------------------------
# F-PY-30: BlockBuster safety & frame-origin classification
# ---------------------------------------------------------------------------


def test_f_py_30_import_hook_and_monitor_avoid_os_path_abspath(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    class BlockingError(Exception):
        pass

    mod_path = tmp_path / "bb_lazymod.py"
    mod_path.write_text("VALUE = 42\ndef compute():\n    return VALUE\n", encoding="utf-8")

    orig_abspath = os.path.abspath
    orig_relpath = os.path.relpath
    orig_getcwd = os.getcwd

    def _in_running_loop() -> bool:
        try:
            asyncio.get_running_loop()
            return True
        except RuntimeError:
            return False

    def _guarded_abspath(path: Any) -> Any:
        if _in_running_loop():
            raise BlockingError("Blocking call to os.path.abspath")
        return orig_abspath(path)

    def _guarded_relpath(path: Any, start: Any = None) -> Any:
        if _in_running_loop():
            raise BlockingError("Blocking call to os.path.relpath")
        if start is None:
            return orig_relpath(path)
        return orig_relpath(path, start)

    def _guarded_getcwd() -> str:
        if _in_running_loop():
            raise BlockingError("Blocking call to os.getcwd")
        return orig_getcwd()

    monkeypatch.setattr(os.path, "abspath", _guarded_abspath)
    monkeypatch.setattr(os.path, "relpath", _guarded_relpath)
    monkeypatch.setattr(os, "getcwd", _guarded_getcwd)

    computed: list[int] = []

    async def target() -> None:
        sys.path.insert(0, str(tmp_path))
        try:
            import bb_lazymod  # type: ignore[import-not-found]

            computed.append(bb_lazymod.compute())
        finally:
            if str(tmp_path) in sys.path:
                sys.path.remove(str(tmp_path))
            sys.modules.pop("bb_lazymod", None)

    res = _session(
        tmp_path / "run",
        record_manifest=True,
        project_root=tmp_path,
        include_paths=[tmp_path],
    ).run(target)
    assert res.status == "pass"
    assert computed == [42]


def test_f_py_30_raw_event_condition_and_thread_start_suspend_blockbuster(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    fake_bb = types.ModuleType("blockbuster.blockbuster")
    skip_local = _orig.orig_local()
    skip_local.value = False
    fake_bb._skip = skip_local  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "blockbuster.blockbuster", fake_bb)

    assert fake_bb._skip.value is False
    with _orig.suspend_blockbuster():
        assert fake_bb._skip.value is True
        with _orig.suspend_blockbuster():
            assert fake_bb._skip.value is True
        assert fake_bb._skip.value is True
    assert fake_bb._skip.value is False

    ev = _orig.RawEvent()
    ev.set()
    assert ev.wait(1.0) is True
    ev.clear()
    assert fake_bb._skip.value is False

    cond = _orig.RawCondition(_orig.orig_Lock())
    with cond:
        assert cond.wait(0.0) is False
        cond.notify_all()
    assert fake_bb._skip.value is False

    async def target() -> None:
        done = threading.Event()
        worker = threading.Thread(target=done.set, name="BBSuspendWorker")
        worker.start()
        assert done.wait(5.0)
        worker.join(timeout=5.0)

    res = _session(tmp_path / "run").run(target)
    assert res.status == "pass"
    assert fake_bb._skip.value is False


def test_f_py_30_rewindpy_origin_blocking_error_classified_as_harness_error(
    tmp_path: Path,
) -> None:
    class BlockingError(Exception):
        pass

    def user_target() -> None:
        raise BlockingError("Blocking call to os.stat")

    res_user = _session(tmp_path / "run_user", suppress_exceptions=True).run(user_target)
    assert res_user.status == "fail"
    assert res_user.failure is not None
    assert res_user.failure.kind == "exception"

    rw_code = compile(
        "raise BlockingError('Blocking call to os.path.abspath')",
        str(patch.__file__),
        "exec",
    )

    def rewindpy_target() -> None:
        exec(rw_code, {"BlockingError": BlockingError})

    res_rw = _session(tmp_path / "run_rw", suppress_exceptions=True).run(rewindpy_target)
    assert res_rw.status == "harness_error"
    assert res_rw.failure is not None
    assert res_rw.failure.kind == "harness_error"
    assert "raised inside rewindpy" in res_rw.failure.message


def test_f_py_30_real_blockbuster_if_installed(tmp_path: Path) -> None:
    bb = pytest.importorskip("blockbuster")

    pkg_dir = tmp_path / "bblib_pkg"
    pkg_dir.mkdir(parents=True, exist_ok=True)
    (pkg_dir / "__init__.py").write_text("", encoding="utf-8")
    (pkg_dir / "lazymod.py").write_text("VALUE = 7\n", encoding="utf-8")

    observed: list[int] = []

    async def target() -> None:
        sys.path.insert(0, str(tmp_path))
        try:
            with bb.blockbuster_ctx("bblib_pkg"):
                import bblib_pkg.lazymod  # type: ignore[import-not-found]

                observed.append(bblib_pkg.lazymod.VALUE)
                done = threading.Event()
                worker = threading.Thread(target=done.set, name="RealBBWorker")
                worker.start()
                assert done.wait(5.0)
                worker.join(timeout=5.0)
        finally:
            if str(tmp_path) in sys.path:
                sys.path.remove(str(tmp_path))
            for mod_name in ("bblib_pkg.lazymod", "bblib_pkg"):
                sys.modules.pop(mod_name, None)

    res = _session(
        tmp_path / "run",
        record_manifest=True,
        project_root=tmp_path,
        include_paths=[tmp_path],
    ).run(target)
    assert res.status == "pass"
    assert observed == [7]


# ---------------------------------------------------------------------------
# F-PY-31: Geometric virtual-clock poll quantum growth
# ---------------------------------------------------------------------------


def test_f_py_31_wall_clock_deadline_poll_loop_finishes_within_budget(tmp_path: Path) -> None:
    for seed in (0, 1, 2):
        count = 0

        def target() -> None:
            nonlocal count
            lock = threading.Lock()
            start = time.time()
            count = 0
            while (time.time() - start) < 1.0:
                with lock:
                    count += 1

        res = _session(tmp_path / f"run_{seed}", seed=seed, max_steps=100_000).run(target)
        assert res.status == "pass"
        assert res.steps < 20_000
        assert res.virtual_time_ns >= 1_000_000_000
        assert count > 0


def test_f_py_31_monotonic_deadline_poll_loop_finishes_within_budget(tmp_path: Path) -> None:
    def target() -> None:
        lock = threading.Lock()
        start = time.monotonic()
        prev = time.monotonic_ns()
        while (time.monotonic() - start) < 1.0:
            cur = time.monotonic_ns()
            assert cur > prev
            prev = cur
            with lock:
                pass

    res = _session(tmp_path / "run", seed=0, max_steps=100_000).run(target)
    assert res.status == "pass"
    assert res.steps < 20_000
    assert res.virtual_time_ns >= 1_000_000_000


def test_f_py_31_poll_quantum_capped_by_sleeping_thread_timer(tmp_path: Path) -> None:
    flag: dict[str, bool] = {"done": False}

    def target() -> None:
        flag["done"] = False
        lock = threading.Lock()

        def sleeper() -> None:
            time.sleep(0.05)
            flag["done"] = True

        t1 = threading.Thread(target=sleeper, name="Sleeper50ms")
        t1.start()
        try:
            start = time.time()
            while not flag["done"] and (time.time() - start) < 5.0:
                with lock:
                    pass
        finally:
            t1.join(timeout=5.0)

    res = _session(tmp_path / "run", seed=0, max_steps=100_000).run(target)
    assert res.status == "pass"
    assert flag["done"] is True
    assert res.virtual_time_ns < 500_000_000


# ---------------------------------------------------------------------------
# F-PY-32: Uncaught child-thread exception & portal cancellation
# ---------------------------------------------------------------------------


def test_f_py_32_uncaught_child_thread_error_aborts_unbounded_asyncio_wait(
    tmp_path: Path,
) -> None:
    async def target() -> None:
        fut = asyncio.get_running_loop().create_future()

        def crash() -> None:
            raise RuntimeError("portal worker crashed")

        worker = threading.Thread(target=crash, name="CrashingWorker")
        worker.start()
        await fut

    wall_start = _orig.orig_monotonic()
    res = _session(
        tmp_path / "run",
        seed=0,
        timeout_virtual_ns=30_000_000_000,
        suppress_exceptions=True,
    ).run(target)
    wall_elapsed = _orig.orig_monotonic() - wall_start

    assert wall_elapsed < 5.0
    assert res.status == "fail"
    assert res.failure is not None
    assert "portal worker crashed" in res.failure.message


def test_f_py_32_two_loop_portal_cancellation_passes(tmp_path: Path) -> None:
    for seed in (0, 1, 2):

        async def target() -> None:
            portal_ready = threading.Event()
            portal_box: list[asyncio.AbstractEventLoop] = []

            def portal_main() -> None:
                loop = asyncio.new_event_loop()
                asyncio.set_event_loop(loop)
                portal_box.append(loop)
                portal_ready.set()
                try:
                    loop.run_forever()
                finally:
                    loop.close()

            portal_thread = threading.Thread(target=portal_main, name="PortalLoop")
            portal_thread.start()
            try:
                assert portal_ready.wait(5.0)
                portal_loop = portal_box[0]
                host_loop = asyncio.get_running_loop()
                entered = threading.Event()
                cleaned = threading.Event()
                cleaned_fut = host_loop.create_future()

                async def remote() -> None:
                    entered.set()
                    try:
                        await asyncio.sleep(math.inf)
                    finally:
                        cleaned.set()
                        host_loop.call_soon_threadsafe(
                            lambda: None if cleaned_fut.done() else cleaned_fut.set_result(True)
                        )

                cfut = asyncio.run_coroutine_threadsafe(remote(), portal_loop)
                while not entered.is_set():
                    await asyncio.sleep(0.001)
                cfut.cancel()
                await asyncio.wait_for(cleaned_fut, timeout=5.0)
                assert cleaned.is_set()
                try:
                    cfut.result(timeout=5.0)
                except concurrent.futures.CancelledError:
                    pass
            finally:
                if portal_box:
                    portal_box[0].call_soon_threadsafe(portal_box[0].stop)
                portal_thread.join(timeout=5.0)

        res = _session(tmp_path / f"run_{seed}", seed=seed).run(target)
        assert res.status == "pass"


# ---------------------------------------------------------------------------
# F-PY-33: Early-bound Thread/Event/Future & honest deadlock detector
# ---------------------------------------------------------------------------


def test_f_py_33_early_bound_thread_event_and_future_pass(tmp_path: Path) -> None:
    assert not patch._PATCHED
    EarlyThread = _orig.orig_Thread
    EarlyEvent = _orig.orig_stdlib_Event
    EarlyFuture = concurrent.futures.Future

    class EarlySubThread(EarlyThread):  # type: ignore[misc, valid-type]
        def __init__(self, ev: Any) -> None:
            super().__init__(daemon=True)
            self._ev = ev

        def run(self) -> None:
            self._ev.set()

    def early_thread_event() -> None:
        ev = EarlyEvent()
        th = EarlyThread(target=ev.set, daemon=True)
        th.start()
        assert th.ident is not None
        assert ev.wait(5)
        th.join()
        assert not th.is_alive()

    def early_thread_future() -> None:
        fut: concurrent.futures.Future[int] = EarlyFuture()
        th = EarlyThread(target=lambda: fut.set_result(42), daemon=True)
        th.start()
        assert fut.result(5) == 42
        th.join()

    def early_subclass() -> None:
        ev = EarlyEvent()
        th = EarlySubThread(ev)
        th.start()
        assert ev.wait(5)
        th.join()

    for name, fn in (
        ("early_thread_event", early_thread_event),
        ("early_thread_future", early_thread_future),
        ("early_subclass", early_subclass),
    ):
        res = _session(tmp_path / f"run_{name}").run(fn)
        assert res.status == "pass", f"{name} failed: {res.failure}"
        assert res.unmanaged_threads_observed is None


def test_f_py_33_deadlock_detector_honest_with_unmanaged_thread(tmp_path: Path) -> None:
    gate = _orig.orig_Event()

    def target() -> None:
        unmanaged = _orig.orig_Thread(
            target=lambda: gate.wait(2.0),
            name="RogueUnmanaged",
            daemon=True,
        )
        unmanaged._started = _orig.orig_Event()
        _orig.orig_Thread_start(unmanaged)
        try:
            threading.Event().wait()
        finally:
            gate.set()
            _orig.orig_Thread_join(unmanaged, timeout=2.0)

    res = _session(
        tmp_path / "run",
        seed=0,
        fail_on_unmanaged=False,
        unmanaged_policy="ignore",
        suppress_exceptions=True,
    ).run(target)
    assert res.status == "unmanaged_error"
    assert res.failure is not None
    assert res.failure.kind == "unmanaged_thread"
    assert "RogueUnmanaged" in res.failure.message


# ---------------------------------------------------------------------------
# F-PREEMPT-60: Python TZ / Locale chaos applies and restores cleanly
# ---------------------------------------------------------------------------


def test_f_preempt_60_tz_chaos_applies_and_restores(tmp_path: Path) -> None:
    orig_tz = os.environ.get("TZ")
    observed_tzs: set[str | None] = set()

    for seed in range(10):
        sess = _session(
            tmp_path / f"run_tz_{seed}",
            seed=seed,
            tz_chaos=True,
            check_state_leak=True,
        )

        def target() -> None:
            tz_val = os.environ.get("TZ")
            assert tz_val == sess.effective_timezone
            assert tz_val == TimezoneChaosController.pick_timezone(seed)
            observed_tzs.add(tz_val)

        res = sess.run(target)
        assert res.status == "pass"
        assert os.environ.get("TZ") == orig_tz

    assert len(observed_tzs) >= 2

    def failing_target() -> None:
        raise ValueError("boom")

    res_err = _session(
        tmp_path / "run_tz_err",
        seed=3,
        tz_chaos=True,
        suppress_exceptions=True,
    ).run(failing_target)
    assert res_err.status == "fail"
    assert os.environ.get("TZ") == orig_tz


def test_f_preempt_60_locale_chaos_applies_and_restores(tmp_path: Path) -> None:
    orig_lc = os.environ.get("LC_ALL")
    orig_setlocale = locale.setlocale(locale.LC_ALL, None)
    observed_locales: set[str | None] = set()

    for seed in range(10):
        sess = _session(
            tmp_path / f"run_lc_{seed}",
            seed=seed,
            locale_chaos=True,
            check_state_leak=True,
        )

        def target() -> None:
            lc_val = os.environ.get("LC_ALL")
            assert lc_val == sess.effective_locale
            assert lc_val == LocaleChaosController.pick_locale(seed)
            observed_locales.add(lc_val)

        res = sess.run(target)
        assert res.status == "pass"
        assert os.environ.get("LC_ALL") == orig_lc
        assert locale.setlocale(locale.LC_ALL, None) == orig_setlocale

    assert len(observed_locales) >= 2

    def failing_target() -> None:
        raise ValueError("boom")

    res_err = _session(
        tmp_path / "run_lc_err",
        seed=3,
        locale_chaos=True,
        suppress_exceptions=True,
    ).run(failing_target)
    assert res_err.status == "fail"
    assert os.environ.get("LC_ALL") == orig_lc
    assert locale.setlocale(locale.LC_ALL, None) == orig_setlocale


# ---------------------------------------------------------------------------
# F-PREEMPT-61: NonDex directory-listing APIs shuffle & replay
# ---------------------------------------------------------------------------


def test_f_preempt_61_nondex_directory_listing_apis_shuffle_and_replay(tmp_path: Path) -> None:
    data_dir = tmp_path / "files"
    sub_dir = data_dir / "sub"
    sub_dir.mkdir(parents=True, exist_ok=True)
    for i in range(8):
        (data_dir / f"f{i}.txt").write_text(str(i), encoding="utf-8")
    for i in range(4):
        (sub_dir / f"s{i}.txt").write_text(str(i), encoding="utf-8")

    expected_top = {f"f{i}.txt" for i in range(8)} | {"sub"}
    expected_txt = {f"f{i}.txt" for i in range(8)}
    expected_rglob = expected_txt | {f"s{i}.txt" for i in range(4)}

    def _scandir_names() -> tuple[str, ...]:
        with os.scandir(data_dir) as it:
            return tuple(e.name for e in it)

    def collect_all() -> dict[str, tuple[str, ...]]:
        return {
            "os.listdir": tuple(os.listdir(data_dir)),
            "os.scandir": _scandir_names(),
            "glob.glob": tuple(os.path.basename(p) for p in glob.glob(str(data_dir / "*.txt"))),
            "glob.iglob": tuple(os.path.basename(p) for p in glob.iglob(str(data_dir / "*.txt"))),
            "Path.iterdir": tuple(p.name for p in Path(data_dir).iterdir()),
            "Path.glob": tuple(p.name for p in Path(data_dir).glob("*.txt")),
            "Path.rglob": tuple(p.name for p in Path(data_dir).rglob("*.txt")),
        }

    expected_sets = {
        "os.listdir": expected_top,
        "os.scandir": expected_top,
        "glob.glob": expected_txt,
        "glob.iglob": expected_txt,
        "Path.iterdir": expected_top,
        "Path.glob": expected_txt,
        "Path.rglob": expected_rglob,
    }

    orderings_by_api: dict[str, set[tuple[str, ...]]] = {k: set() for k in expected_sets}
    seed2_first: dict[str, tuple[str, ...]] = {}

    for seed in range(6):
        captured: dict[str, tuple[str, ...]] = {}

        def target() -> None:
            nonlocal captured
            captured = collect_all()

        res = _session(
            tmp_path / f"run_seed_{seed}",
            seed=seed,
            listdir_shuffle=True,
            project_root=tmp_path,
            include_paths=[_TESTS_DIR],
        ).run(target)
        assert res.status == "pass"

        for api_name, exp_set in expected_sets.items():
            names = captured[api_name]
            assert len(names) == len(exp_set)
            assert set(names) == exp_set
            orderings_by_api[api_name].add(names)

        if seed == 2:
            seed2_first = dict(captured)

    for api_name, variants in orderings_by_api.items():
        assert len(variants) >= 2, f"{api_name} did not produce >=2 orderings across seeds"

    seed2_replay: dict[str, tuple[str, ...]] = {}

    def replay_target() -> None:
        nonlocal seed2_replay
        seed2_replay = collect_all()

    res_replay = _session(
        tmp_path / "run_seed_2_replay",
        seed=2,
        listdir_shuffle=True,
        project_root=tmp_path,
        include_paths=[_TESTS_DIR],
    ).run(replay_target)
    assert res_replay.status == "pass"
    assert seed2_replay == seed2_first

    single_calls: list[tuple[str, Any]] = [
        ("iterdir", lambda: list(Path(data_dir).iterdir())),
        ("glob", lambda: glob.glob(str(data_dir / "*.txt"))),
        ("path_glob", lambda: list(Path(data_dir).glob("*.txt"))),
    ]
    for label, call in single_calls:
        run_dir = tmp_path / f"run_single_{label}"
        res_single = _session(
            run_dir,
            seed=1,
            listdir_shuffle=True,
            project_root=tmp_path,
            include_paths=[_TESTS_DIR],
        ).run(call)
        assert res_single.status == "pass"
        events = _read_events(run_dir)
        shuffle_events = [ev for ev in events if ev.get("op") == "fs.listdir_shuffle"]
        assert len(shuffle_events) == 1, f"{label} emitted {len(shuffle_events)} shuffle events"

    patch.uninstall_patches()
    assert glob.glob is _orig.orig_glob_glob
    assert glob.iglob is _orig.orig_glob_iglob
    assert Path.iterdir is _orig.orig_Path_iterdir
    assert Path.glob is _orig.orig_Path_glob
    assert Path.rglob is _orig.orig_Path_rglob
    assert os.listdir is _orig.orig_listdir
    assert os.scandir is _orig.orig_scandir
