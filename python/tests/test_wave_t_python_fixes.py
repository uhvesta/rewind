"""Regression tests for Wave T Carbon Python findings (T-PY-01..02)."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import unittest
import unittest.case
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from rewindpy import patch, worker
from rewindpy.protocol import ProbeOutcome, WorkerConfig, read_probe_outcome, write_probe_outcome
from rewindpy.runtime import RewindSession


@pytest.fixture(autouse=True)
def _clean_wave_t_state():
    was_patched = patch._PATCHED
    patch.uninstall_patches()
    saved_cleanups = list(getattr(unittest.case, "_module_cleanups", []))
    unittest.case._module_cleanups.clear()
    try:
        yield
    finally:
        unittest.case._module_cleanups.clear()
        unittest.case._module_cleanups.extend(saved_cleanups)
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()


def _make_worker_cfg(
    *,
    run_id: str,
    run_dir: Path,
    target: str,
    project_root: Path,
    target_kind: str = "pytest",
    probe_outcome_path: Path | None = None,
    probe_outcome_slot: int = 0,
) -> WorkerConfig:
    return WorkerConfig(
        run_id=run_id,
        run_dir=run_dir,
        mode="run",
        strategy="pct",
        seed=1,
        depth=2,
        max_steps=50_000,
        timeout_virtual_ns=5_000_000_000,
        fork_from_step=None,
        parent_schedule_path=None,
        parent_events_path=None,
        target=target,
        target_kind=target_kind,
        preempt_on="shared-op",
        debug=False,
        unmanaged_block_ms=0,
        project_root=project_root,
        record_manifest=False,
        probe_outcome_path=probe_outcome_path,
        probe_outcome_slot=probe_outcome_slot,
    )


def _run_without_pytest_file(
    tmp_path: Path,
    filename: str,
    code: str,
    *,
    target_suffix: str = "",
    run_id: str,
) -> tuple[Any, str]:
    mod_path = tmp_path / filename
    mod_path.write_text(code, encoding="utf-8")
    mod_name = mod_path.stem
    sys.modules.pop(mod_name, None)
    target = f"{filename}{target_suffix}"
    fn, inc = worker._build_target_callable(
        SimpleNamespace(target_kind="pytest", target=target),
        tmp_path,
    )
    res = RewindSession(
        run_dir=tmp_path / run_id,
        seed=1,
        include_paths=inc,
        project_root=tmp_path,
        track_target_reached=True,
        target_name=target,
        suppress_exceptions=True,
    ).run(fn)
    return res, mod_name


# ---------------------------------------------------------------------------
# T-PY-01: _run_in_module_and_class_scope owns unittest.doModuleCleanups()
# ---------------------------------------------------------------------------


def test_t_py_01_without_pytest_module_cleanups_pure_mixed_and_targeted(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.syspath_prepend(str(tmp_path))
    monkeypatch.setattr(worker.importlib.util, "find_spec", lambda _name: None)

    # 1. Pure pytest-style module (no unittest.TestCase) executes addModuleCleanup LIFO
    #    after teardown_module, both on whole-module and targeted runs.
    pure_code = """
import unittest

LOG = []

def setup_module(mod):
    LOG.append("setup_module")
    unittest.addModuleCleanup(lambda: LOG.append("cleanup_1"))

def teardown_module(mod):
    LOG.append("teardown_module")

def test_fn():
    LOG.append("test_fn")
    unittest.addModuleCleanup(lambda: LOG.append("cleanup_2"))

class TestSuite:
    @classmethod
    def setup_class(cls):
        LOG.append("setup_class")

    @classmethod
    def teardown_class(cls):
        LOG.append("teardown_class")

    def test_method(self):
        LOG.append("test_method")
        unittest.addModuleCleanup(lambda: LOG.append("cleanup_3"))
"""
    for suffix, expected in (
        (
            "",
            [
                "setup_module",
                "test_fn",
                "setup_class",
                "test_method",
                "teardown_class",
                "teardown_module",
                "cleanup_3",
                "cleanup_2",
                "cleanup_1",
            ],
        ),
        (
            "::test_fn",
            ["setup_module", "test_fn", "teardown_module", "cleanup_2", "cleanup_1"],
        ),
        (
            "::TestSuite",
            [
                "setup_module",
                "setup_class",
                "test_method",
                "teardown_class",
                "teardown_module",
                "cleanup_3",
                "cleanup_1",
            ],
        ),
        (
            "::TestSuite::test_method",
            [
                "setup_module",
                "setup_class",
                "test_method",
                "teardown_class",
                "teardown_module",
                "cleanup_3",
                "cleanup_1",
            ],
        ),
    ):
        res, mod_name = _run_without_pytest_file(
            tmp_path,
            "tpy01_pure.py",
            pure_code,
            target_suffix=suffix,
            run_id=f"run_pure_{suffix.replace(':', '_') or 'all'}",
        )
        assert res.status == "pass", (suffix, res.failure)
        assert res.target_reached is True
        assert sys.modules[mod_name].LOG == expected
        assert unittest.case._module_cleanups == []

    # 2. Pure pytest-style module with NO setup_module/teardown_module still runs addModuleCleanup.
    res_no_hooks, mod_no_hooks = _run_without_pytest_file(
        tmp_path,
        "tpy01_no_hooks.py",
        """
import unittest

LOG = []

def test_only():
    LOG.append("test_only")
    unittest.addModuleCleanup(lambda: LOG.append("cleanup_no_hooks"))
""",
        run_id="run_no_hooks",
    )
    assert res_no_hooks.status == "pass", res_no_hooks.failure
    assert sys.modules[mod_no_hooks].LOG == ["test_only", "cleanup_no_hooks"]
    assert unittest.case._module_cleanups == []

    # 3. Mixed pytest + unittest module runs cleanups registered anywhere AFTER tearDownModule.
    mixed_code = """
import unittest

LOG = []

def setUpModule():
    LOG.append("setUpModule")
    unittest.addModuleCleanup(lambda: LOG.append("cleanup_from_setup"))

def tearDownModule():
    LOG.append("tearDownModule")

def test_pt():
    LOG.append("test_pt")
    unittest.addModuleCleanup(lambda: LOG.append("cleanup_from_pt"))

class UtCase(unittest.TestCase):
    def setUp(self):
        unittest.addModuleCleanup(lambda: LOG.append("cleanup_from_ut_setup"))

    def test_ut(self):
        LOG.append("test_ut")
        unittest.addModuleCleanup(lambda: LOG.append("cleanup_from_ut_body"))
"""
    res_mix, mod_mix = _run_without_pytest_file(
        tmp_path,
        "tpy01_mixed.py",
        mixed_code,
        run_id="run_mixed",
    )
    assert res_mix.status == "pass", res_mix.failure
    assert res_mix.target_reached is True
    assert sys.modules[mod_mix].LOG == [
        "setUpModule",
        "test_pt",
        "test_ut",
        "tearDownModule",
        "cleanup_from_ut_body",
        "cleanup_from_ut_setup",
        "cleanup_from_pt",
        "cleanup_from_setup",
    ]
    assert unittest.case._module_cleanups == []

    # 4. Explicit unittest selector with setup_module/teardown_module runs cleanups AFTER teardown_module.
    res_ut_sel, mod_ut_sel = _run_without_pytest_file(
        tmp_path,
        "tpy01_ut_sel.py",
        """
import unittest

LOG = []

def setup_module(mod):
    LOG.append("setup_module")
    unittest.addModuleCleanup(lambda: LOG.append("cleanup_setup"))

def teardown_module(mod):
    LOG.append("teardown_module")

class UtCase(unittest.TestCase):
    def test_one(self):
        LOG.append("test_one")
        unittest.addModuleCleanup(lambda: LOG.append("cleanup_ut"))
""",
        target_suffix="::UtCase::test_one",
        run_id="run_ut_sel",
    )
    assert res_ut_sel.status == "pass", res_ut_sel.failure
    assert sys.modules[mod_ut_sel].LOG == [
        "setup_module",
        "test_one",
        "teardown_module",
        "cleanup_ut",
        "cleanup_setup",
    ]
    assert unittest.case._module_cleanups == []


def test_t_py_01_without_pytest_module_cleanups_on_failures_and_propagation(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, recwarn: pytest.WarningsRecorder
) -> None:
    monkeypatch.syspath_prepend(str(tmp_path))
    monkeypatch.setattr(worker.importlib.util, "find_spec", lambda _name: None)

    # 1. Setup failure (both pure pytest and mixed) skips teardown & bodies, runs cleanups LIFO.
    for tag, extra_ut in (
        ("pure", ""),
        (
            "mixed",
            "\nclass UtCase(unittest.TestCase):\n    def test_ut(self): LOG.append('ut')\n",
        ),
    ):
        res_sf, mod_sf = _run_without_pytest_file(
            tmp_path,
            f"tpy01_setup_fail_{tag}.py",
            f"""
import unittest

LOG = []

def setUpModule():
    LOG.append("setup_start")
    unittest.addModuleCleanup(lambda: LOG.append("cleanup_1"))
    unittest.addModuleCleanup(lambda: LOG.append("cleanup_2"))
    raise RuntimeError("setup boom")

def tearDownModule():
    LOG.append("teardown_must_not_run")

def test_pt():
    LOG.append("body_must_not_run")
{extra_ut}
""",
            run_id=f"run_setup_fail_{tag}",
        )
        assert res_sf.status == "fail", (tag, res_sf)
        assert res_sf.target_reached is False
        assert res_sf.failure is not None and "setup boom" in res_sf.failure.message
        assert sys.modules[mod_sf].LOG == ["setup_start", "cleanup_2", "cleanup_1"]
        assert unittest.case._module_cleanups == []

    # 2. Body failure and tearDownModule failure still execute module cleanups in order.
    res_bf, mod_bf = _run_without_pytest_file(
        tmp_path,
        "tpy01_body_fail.py",
        """
import unittest

LOG = []

def setup_module(mod):
    unittest.addModuleCleanup(lambda: LOG.append("cleanup_after_body_fail"))

def teardown_module(mod):
    LOG.append("teardown_module")

def test_fail():
    LOG.append("test_fail")
    assert False, "body assertion"
""",
        run_id="run_body_fail",
    )
    assert res_bf.status == "fail"
    assert res_bf.target_reached is True
    assert res_bf.failure is not None and res_bf.failure.kind == "assertion"
    assert sys.modules[mod_bf].LOG == ["test_fail", "teardown_module", "cleanup_after_body_fail"]
    assert unittest.case._module_cleanups == []

    res_tdf, mod_tdf = _run_without_pytest_file(
        tmp_path,
        "tpy01_td_fail.py",
        """
import unittest

LOG = []

def setUpModule():
    unittest.addModuleCleanup(lambda: LOG.append("cleanup_after_td_fail"))

def tearDownModule():
    LOG.append("tearDownModule_fail")
    raise RuntimeError("teardown boom")

def test_ok():
    LOG.append("test_ok")
""",
        run_id="run_td_fail",
    )
    assert res_tdf.status == "fail"
    assert res_tdf.target_reached is True
    assert res_tdf.failure is not None and "teardown boom" in res_tdf.failure.message
    assert sys.modules[mod_tdf].LOG == ["test_ok", "tearDownModule_fail", "cleanup_after_td_fail"]
    assert unittest.case._module_cleanups == []

    # 3. Module cleanup failure after passing tests propagates through execute_worker_config WorkerResult.
    (tmp_path / "tpy01_cleanup_fail.py").write_text(
        """
import unittest

LOG = []

def setUpModule():
    def _bad_cleanup():
        LOG.append("bad_cleanup")
        raise RuntimeError("cleanup exploded")
    unittest.addModuleCleanup(_bad_cleanup)
    unittest.addModuleCleanup(lambda: LOG.append("first_cleanup"))

def tearDownModule():
    LOG.append("tearDownModule")

def test_pt():
    LOG.append("test_pt")

class UtCase(unittest.TestCase):
    def test_ut(self):
        LOG.append("test_ut")
""",
        encoding="utf-8",
    )
    sys.modules.pop("tpy01_cleanup_fail", None)
    run_cf = tmp_path / "run_cleanup_fail_worker"
    res_cf = worker.execute_worker_config(
        _make_worker_cfg(
            run_id="t01-cf",
            run_dir=run_cf,
            target="tpy01_cleanup_fail.py",
            project_root=tmp_path,
        ),
        write_result=True,
    )
    assert res_cf.status == "fail", res_cf
    assert res_cf.exit_code == 1
    assert res_cf.target_reached is True
    assert res_cf.failure is not None and "cleanup exploded" in res_cf.failure.message
    raw_cf = json.loads((run_cf / ".worker_result.json").read_text(encoding="utf-8"))
    assert raw_cf["status"] == "fail"
    assert "cleanup exploded" in raw_cf["failure"]["message"]
    assert sys.modules["tpy01_cleanup_fail"].LOG == [
        "test_pt",
        "test_ut",
        "tearDownModule",
        "first_cleanup",
        "bad_cleanup",
    ]
    assert unittest.case._module_cleanups == []

    # 4. Module cleanup failure on setup failure also propagates with target_reached=False.
    res_scf, mod_scf = _run_without_pytest_file(
        tmp_path,
        "tpy01_setup_and_cleanup_fail.py",
        """
import unittest

LOG = []

def setUpModule():
    def _bad():
        LOG.append("cleanup_boom")
        raise RuntimeError("cleanup failed during setup unwind")
    unittest.addModuleCleanup(_bad)
    raise RuntimeError("setup boom")

def test_pt():
    LOG.append("must_not_run")
""",
        run_id="run_setup_cleanup_fail",
    )
    assert res_scf.status == "fail"
    assert res_scf.target_reached is False
    assert res_scf.failure is not None and "cleanup failed during setup unwind" in res_scf.failure.message
    assert sys.modules[mod_scf].LOG == ["cleanup_boom"]
    assert unittest.case._module_cleanups == []

    # 5. Async module cleanup registered in pure pytest module is rejected as harness_error.
    res_async_mc, mod_async_mc = _run_without_pytest_file(
        tmp_path,
        "tpy01_async_cleanup.py",
        """
import unittest

LOG = []

async def _async_cleanup():
    LOG.append("async_must_not_run")

def test_ok():
    LOG.append("test_ok")
    unittest.addModuleCleanup(_async_cleanup)
""",
        run_id="run_async_cleanup",
    )
    assert res_async_mc.status == "harness_error", res_async_mc
    assert res_async_mc.failure is not None and res_async_mc.failure.kind == "harness_error"
    assert res_async_mc.target_reached is True
    assert sys.modules[mod_async_mc].LOG == ["test_ok"]
    assert unittest.case._module_cleanups == []
    assert [w for w in recwarn if "never awaited" in str(w.message)] == []


# ---------------------------------------------------------------------------
# T-PY-02: Import-time SystemExit cleans sys.modules and emits harness_error
# ---------------------------------------------------------------------------


def test_t_py_02_load_module_cleans_sys_modules_on_base_exception(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.syspath_prepend(str(tmp_path))

    pkg = tmp_path / "tpy02_pkg"
    pkg.mkdir()
    (pkg / "__init__.py").write_text("", encoding="utf-8")
    mod_exit = pkg / "exit_on_import.py"
    mod_exit.write_text("PARTIAL = 1\nraise SystemExit(0)\n", encoding="utf-8")

    helper_exit = tmp_path / "tpy02_helper_exit.py"
    helper_exit.write_text("raise SystemExit(0)\n", encoding="utf-8")
    mod_transitive = tmp_path / "tpy02_transitive.py"
    mod_transitive.write_text("import tpy02_helper_exit\n", encoding="utf-8")

    mod_kb = tmp_path / "tpy02_kb_exit.py"
    mod_kb.write_text("raise KeyboardInterrupt()\n", encoding="utf-8")

    for name in ("tpy02_pkg.exit_on_import", "tpy02_helper_exit", "tpy02_transitive", "tpy02_kb_exit"):
        sys.modules.pop(name, None)

    with pytest.raises(SystemExit) as exc_info:
        worker._load_module_from_path(mod_exit, tmp_path)
    assert exc_info.value.code == 0
    assert "tpy02_pkg.exit_on_import" not in sys.modules

    with pytest.raises(SystemExit):
        worker._load_module_from_path(mod_transitive, tmp_path)
    assert "tpy02_transitive" not in sys.modules
    assert "tpy02_helper_exit" not in sys.modules

    with pytest.raises(KeyboardInterrupt):
        worker._load_module_from_path(mod_kb, tmp_path)
    assert "tpy02_kb_exit" not in sys.modules


def test_t_py_02_import_time_system_exit_publishes_harness_error_and_cleans_modules(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.syspath_prepend(str(tmp_path))

    for mod_name, body in (
        ("test_tpy02_exit0", "raise SystemExit(0)\n\ndef test_never(): pass\n"),
        ("test_tpy02_exit2", "raise SystemExit(2)\n\ndef test_never(): pass\n"),
        ("test_tpy02_exit_msg", "import sys\nsys.exit('abort import')\n\ndef test_never(): pass\n"),
    ):
        (tmp_path / f"{mod_name}.py").write_text(body, encoding="utf-8")

    po_path = tmp_path / ".probe_outcome.bin"
    stale_pass = ProbeOutcome(
        status="pass",
        exit_code=0,
        steps=10,
        virtual_time_ns=50,
        event_count=2,
        flags=0,
        event_hash_bytes=b"\x22" * 32,
        seed=9,
    )

    # 1. With pytest absent (_without_pytest path), both file and nodeid targets produce
    #    structured harness_error WorkerResult with target_reached=False and no sys.modules leak.
    with monkeypatch.context() as mp:
        mp.setattr(worker.importlib.util, "find_spec", lambda _name: None)
        for idx, (mod_name, target) in enumerate(
            (
                ("test_tpy02_exit0", "test_tpy02_exit0.py"),
                ("test_tpy02_exit0", "test_tpy02_exit0.py::test_never"),
                ("test_tpy02_exit2", "test_tpy02_exit2.py"),
                ("test_tpy02_exit_msg", "test_tpy02_exit_msg.py"),
            )
        ):
            sys.modules.pop(mod_name, None)
            write_probe_outcome(po_path, stale_pass, slot_index=0)
            run_dir = tmp_path / f"run_without_pytest_{idx}"
            cfg = _make_worker_cfg(
                run_id=f"t02-nopytest-{idx}",
                run_dir=run_dir,
                target=target,
                project_root=tmp_path,
                target_kind="pytest",
                probe_outcome_path=po_path,
                probe_outcome_slot=0,
            )
            res = worker.execute_worker_config(cfg, write_result=True)
            assert res.status == "harness_error", (target, res)
            assert res.exit_code == 1
            assert res.target_reached is False
            assert res.valid_completion is False
            assert res.failure is not None and res.failure.kind == "harness_error"
            assert "SystemExit" in res.failure.message
            assert mod_name not in sys.modules

            raw_json = json.loads((run_dir / ".worker_result.json").read_text(encoding="utf-8"))
            assert raw_json["status"] == "harness_error"
            assert raw_json["exitCode"] == 1
            assert raw_json["targetReached"] is False
            assert raw_json["validCompletion"] is False
            assert raw_json["failure"]["kind"] == "harness_error"
            assert read_probe_outcome(po_path, slot_index=0).status == "harness_error"

    # 2. With pytest present, collection-time SystemExit(0) also yields harness_error + target_reached=False.
    sys.modules.pop("test_tpy02_exit0", None)
    run_pt = tmp_path / "run_with_pytest"
    res_pt = worker.execute_worker_config(
        _make_worker_cfg(
            run_id="t02-pytest",
            run_dir=run_pt,
            target="test_tpy02_exit0.py",
            project_root=tmp_path,
            target_kind="pytest",
        ),
        write_result=True,
    )
    assert res_pt.status == "harness_error", res_pt
    assert res_pt.exit_code == 1
    assert res_pt.target_reached is False
    assert res_pt.valid_completion is False
    assert res_pt.failure is not None and res_pt.failure.kind == "harness_error"
    assert "test_tpy02_exit0" not in sys.modules
    assert json.loads((run_pt / ".worker_result.json").read_text(encoding="utf-8"))["status"] == "harness_error"

    # 3. With target_kind="unittest" (both direct file and -m unittest CLI), import-time SystemExit(0)
    #    yields harness_error + target_reached=False and leaves sys.modules clean.
    (tmp_path / "ut_tpy02_exit.py").write_text(
        "import unittest\nraise SystemExit(0)\n\nclass Case(unittest.TestCase):\n    def test_a(self): pass\n",
        encoding="utf-8",
    )
    for idx, ut_target in enumerate(("ut_tpy02_exit.py", "-m unittest ut_tpy02_exit.py")):
        sys.modules.pop("ut_tpy02_exit", None)
        run_ut = tmp_path / f"run_ut_{idx}"
        res_ut = worker.execute_worker_config(
            _make_worker_cfg(
                run_id=f"t02-ut-{idx}",
                run_dir=run_ut,
                target=ut_target,
                project_root=tmp_path,
                target_kind="unittest",
            ),
            write_result=True,
        )
        assert res_ut.status == "harness_error", (ut_target, res_ut)
        assert res_ut.target_reached is False
        assert res_ut.valid_completion is False
        assert res_ut.failure is not None and res_ut.failure.kind == "harness_error"
        assert "ut_tpy02_exit" not in sys.modules
        assert json.loads((run_ut / ".worker_result.json").read_text(encoding="utf-8"))["status"] == "harness_error"

    # 4. If _build_target_callable itself raises SystemExit directly, execute_worker_config catches it
    #    and writes a structured harness_error .worker_result.json with target_reached=False.
    with monkeypatch.context() as mp:
        mp.setattr(
            worker,
            "_build_target_callable",
            lambda _cfg, _root: (_ for _ in ()).throw(SystemExit(0)),
        )
        write_probe_outcome(po_path, stale_pass, slot_index=0)
        run_direct = tmp_path / "run_direct_sysexit"
        res_direct = worker.execute_worker_config(
            _make_worker_cfg(
                run_id="t02-direct",
                run_dir=run_direct,
                target="test_tpy02_exit0.py",
                project_root=tmp_path,
                target_kind="pytest",
                probe_outcome_path=po_path,
                probe_outcome_slot=0,
            ),
            write_result=True,
        )
        assert res_direct.status == "harness_error"
        assert res_direct.exit_code == 1
        assert res_direct.target_reached is False
        assert res_direct.valid_completion is False
        assert res_direct.failure is not None and res_direct.failure.kind == "harness_error"
        assert "SystemExit(0)" in res_direct.failure.message
        raw_direct = json.loads((run_direct / ".worker_result.json").read_text(encoding="utf-8"))
        assert raw_direct["status"] == "harness_error"
        assert raw_direct["targetReached"] is False
        with pytest.raises(ValueError, match="Invalid ProbeOutcome magic"):
            read_probe_outcome(po_path, slot_index=0)

    # 5. Subprocess worker invocation (`worker.main`) never exits 0 without .worker_result.json
    #    when pytest is unavailable and target raises SystemExit(0) during import.
    run_sub = tmp_path / "run_subprocess_without_pytest"
    run_sub.mkdir()
    cfg_sub = run_sub / "cfg.json"
    cfg_sub.write_text(
        json.dumps(
            {
                "runId": "t02-sub",
                "runDir": str(run_sub),
                "target": "test_tpy02_exit0.py",
                "targetKind": "pytest",
                "projectRoot": str(tmp_path),
                "strategy": "pct",
                "mode": "run",
                "recordManifest": False,
            }
        ),
        encoding="utf-8",
    )
    src_dir = str(Path(worker.__file__).resolve().parents[1])
    sub_code = (
        "import importlib.util, sys\n"
        "orig = importlib.util.find_spec\n"
        "importlib.util.find_spec = lambda n, p=None: None if n == 'pytest' else orig(n, p)\n"
        "from rewindpy import worker\n"
        "raise SystemExit(worker.main([sys.argv[1]]))\n"
    )
    env = {**os.environ, "PYTHONPATH": src_dir}
    proc = subprocess.run(
        [sys.executable, "-c", sub_code, str(cfg_sub)],
        cwd=tmp_path,
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
        stdin=subprocess.DEVNULL,
    )
    assert proc.returncode == 1, proc.stdout + proc.stderr
    sub_res = json.loads((run_sub / ".worker_result.json").read_text(encoding="utf-8"))
    assert sub_res["status"] == "harness_error"
    assert sub_res["targetReached"] is False
    assert sub_res["validCompletion"] is False
    assert sub_res["failure"]["kind"] == "harness_error"
