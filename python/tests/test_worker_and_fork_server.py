import io
import json
import os
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest

from rewindpy import fork_server, pytest_plugin, worker


def execute(root, kind, target):
    cfg = SimpleNamespace(target_kind=kind, target=target)
    fn, _ = worker._build_target_callable(cfg, root)
    fn()


@pytest.mark.parametrize("param", ["a b", "a::b", "a/b", "x y::z", "x[a::b]"])
def test_nodeid(tmp_path, param):
    (tmp_path / "test_a.py").touch()
    node = f"test_a.py::TestC::test_m[{param}]"
    assert worker._split_nodeid(node) == ["test_a.py", "TestC", f"test_m[{param}]"]
    assert worker._target_args(node, tmp_path) == [node]
    assert worker._target_args(f"'{node}' -s", tmp_path) == [node, "-s"]


def test_unittest(tmp_path, monkeypatch):
    reached = []
    monkeypatch.setattr(worker, "mark_active_target_reached", reached.append)
    monkeypatch.syspath_prepend(str(tmp_path))
    (tmp_path / "test_native_example.py").write_text("""
import unittest
class Sync(unittest.TestCase):
    def test_pass(self): pass
    def test_fail(self): self.fail("sync failure")
class Async(unittest.IsolatedAsyncioTestCase):
    async def test_pass(self): pass
    async def test_fail(self): self.fail("async failure")
""")
    for cls in ("Sync", "Async"):
        execute(tmp_path, "unittest", f"test_native_example.py::{cls}::test_pass")
        assert reached[-1] == f"test_native_example.{cls}.test_pass"
        with pytest.raises(AssertionError, match="failure"):
            execute(tmp_path, "unittest", f"test_native_example.{cls}.test_fail")
        assert reached[-1].endswith(f"{cls}.test_fail")
    with pytest.raises(AssertionError):
        execute(tmp_path, "unittest", ".")
    assert len(reached) == 8
    reached.clear()
    (tmp_path / "empty_example.py").touch()
    with pytest.raises(RuntimeError, match="No unittest tests discovered"):
        execute(tmp_path, "unittest", "empty_example.py")
    assert not reached
    monkeypatch.setattr(worker.importlib.util, "find_spec", lambda name: None)
    execute(tmp_path, "pytest", "test_native_example.py::Sync::test_pass")
    assert reached == ["test_native_example.Sync.test_pass"]


def test_autouse(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    (tmp_path / "pytest.ini").write_text("[pytest]\naddopts = --bad-project-option\n")
    (tmp_path / "conftest.py").write_text("""
import pytest
@pytest.fixture(autouse=True)
def required(monkeypatch):
    monkeypatch.setenv("FIXTURE_RAN", "yes")
""")
    (tmp_path / "test_autouse_example.py").write_text("""
import os
def test_plain():
    assert os.environ["FIXTURE_RAN"] == "yes"
""")
    reached = []
    monkeypatch.setattr(worker, "mark_active_target_reached", reached.append)
    execute(tmp_path, "pytest", "test_autouse_example.py::test_plain")
    assert reached == ["test_autouse_example.py::test_plain"]


def test_preimport(tmp_path, monkeypatch):
    monkeypatch.syspath_prepend(str(tmp_path))
    pkg = tmp_path / "hint_example"
    pkg.mkdir()
    (pkg / "__init__.py").touch()
    script = pkg / "smoke.py"
    script.write_text("sentinel = object()")
    fork_server._preimport_target_hints(["hint_example/smoke.py::test_x"], tmp_path)
    assert "hint_example.smoke" not in sys.modules
    module = worker._load_module_from_path(script, tmp_path)
    assert worker._load_module_from_path(script, tmp_path) is module


def test_redirect(tmp_path):
    subprocess.run([sys.executable, "-c", """
import sys
from pathlib import Path
from rewindpy.fork_server import _redirect_child_fds
_redirect_child_fds(Path(sys.argv[1]))
assert sys.stdin is sys.__stdin__
assert sys.stdout is sys.__stdout__
assert sys.stderr is sys.__stderr__
print("redirected")
""", str(tmp_path)], check=True)
    assert (tmp_path / "worker.stdout.log").read_text().strip() == "redirected"


def test_server(monkeypatch):
    output = io.StringIO()
    monkeypatch.setattr(sys, "stdin", io.StringIO('{"op":"ping"}\n'))
    monkeypatch.setattr(sys, "stdout", output)
    assert fork_server.main([]) == 0
    assert not fork_server._has_background_threads()
    assert json.loads(output.getvalue())["canFork"] == hasattr(os, "fork")


@pytest.mark.skipif(os.name != "posix", reason="select on pipe")
def test_parent_exit(monkeypatch):
    r, w = os.pipe()
    with os.fdopen(r) as reader, os.fdopen(w, "w"):
        monkeypatch.setattr(fork_server.select, "select", lambda *args: ([], [], []))
        assert list(fork_server._rpc_lines(reader, (), -1)) == []


def test_seed_isolation(tmp_path):
    for unsafe in ["test_f[a/b]", "test_f[../escape]", r"test_f[a\b: c]"]:
        safe = pytest_plugin._sanitize_run_dir_component(unsafe)
        assert all(bad not in safe for bad in ["/", "\\", "..", ":", " "])
    (tmp_path / "test_seeds.py").write_text("""
from contextvars import ContextVar
from pathlib import Path
import pytest
v = ContextVar("v", default=0)
@pytest.fixture
def fresh():
    with Path("events").open("a") as out:
        print("setup", file=out)
    yield []
    with Path("events").open("a") as out:
        print("teardown", file=out)
@pytest.mark.parametrize("x", ["../escape"])
def test_f(x, fresh):
    assert v.get() == 0 and fresh == []
    v.set(1)
    fresh.append(x)
""")
    result = subprocess.run(
        [sys.executable, "-m", "pytest", "-p", "rewindpy.pytest_plugin", "-p", "no:cacheprovider", "--rewind",
         "--rewind-seeds=3", "--rewind-store=store", "-q"],
        cwd=tmp_path, capture_output=True, text=True, timeout=30,
        env={**os.environ, "PYTEST_DISABLE_PLUGIN_AUTOLOAD": "1",
             "PYTHONPATH": str(Path(worker.__file__).resolve().parents[1])},
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert (tmp_path / "events").read_text().splitlines() == ["setup", "teardown"] * 3
    assert len(list((tmp_path / "store").iterdir())) == 3


def test_script(tmp_path, monkeypatch):
    monkeypatch.syspath_prepend(str(tmp_path))
    original = sys.argv
    reached = []
    monkeypatch.setattr(worker, "mark_active_target_reached", reached.append)
    script = tmp_path / "script_example.py"
    script.write_text("import sys\nassert sys.argv[1:] == ['a b', 'c']")
    for command in ["script_example.py", "-m script_example"]:
        execute(tmp_path, "script", f"{command} 'a b' c")
        assert sys.argv is original
    script.write_text("if")
    with pytest.raises(SyntaxError):
        execute(tmp_path, "script", script.name)
    script.write_text("import unittest\nclass Tests(unittest.TestCase): pass")
    with pytest.raises(RuntimeError, match="--runner unittest"):
        execute(tmp_path, "script", script.name)
    assert len(reached) == 2


@pytest.mark.skipif(os.name != "posix", reason="select on pipe")
def test_piped_requests_skip_script_import(tmp_path):
    script = tmp_path / "side_effect.py"
    script.write_text("raise SystemExit(42)")
    proc = subprocess.run(
        [sys.executable, "-m", "rewindpy.fork_server", "--project-root", str(tmp_path),
         "--target-hint", script.name, "--skip-target-import"],
        input='{"op":"ping"}\n{"op":"shutdown"}\n',
        capture_output=True, text=True, timeout=15, check=True,
    )
    pong, shutdown = map(json.loads, proc.stdout.splitlines())
    assert pong["canFork"]
    assert shutdown["type"] == "shutdown"


def test_pytest_flags(monkeypatch):
    calls = []
    monkeypatch.setattr(pytest, "main", lambda args, plugins: calls.append(args) or 0)
    worker._run_pytest_with_target_plugin(["test.py"], "test.py")
    worker._run_pytest_with_target_plugin(["--capture=tee-sys", "-o", "addopts=-v"], "test.py")
    assert "-s" in calls[0] and "addopts=" in calls[0]
    assert "-s" not in calls[1] and "addopts=" not in calls[1]
