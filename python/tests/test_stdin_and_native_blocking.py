"""F-PY-04 (A3:I01) stdin liveness sentinel and F-PY-06 (A3:I07) TLS/SQLite native blocking."""

import json
import os
import selectors
import subprocess
import sys
import textwrap
from pathlib import Path

import pytest

import rewindpy
from rewindpy import _orig, patch, scheduler

POSIX = pytest.mark.skipif(os.name != "posix" or not hasattr(__import__("select"), "poll"), reason="POSIX pipes")
SRC = str(Path(rewindpy.__file__).resolve().parent.parent)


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


# ---------------------------------------------------------------------------
# Part 1: the watchdog never reads the target's stdin; the target gets EOF.
# ---------------------------------------------------------------------------


@POSIX
def test_watchdog_never_consumes_control_pipe(monkeypatch):
    # Keep the watchdog synchronous so a regression cannot terminate pytest.
    monkeypatch.setattr(_orig, "orig_start_new_thread", lambda *args: None)
    reader, writer = os.pipe()
    wd = scheduler.ProcessWatchdog(control_fd=reader)
    try:
        assert wd._stdin_fd == reader
        os.write(writer, b"abc")
        assert [wd._is_stdin_eof() for _ in range(5)] == [False] * 5
        os.close(writer)
        writer = None
        assert wd._is_stdin_eof()
        assert wd._is_stdin_eof()
        # Nothing was consumed: all three bytes are still in the pipe, then EOF.
        assert os.read(reader, 10) == b"abc"
        assert os.read(reader, 10) == b""
    finally:
        wd._done.set()
        wd.stop()
        if writer is not None:
            os.close(writer)
    with pytest.raises(OSError):
        os.fstat(reader)  # the watchdog owned and closed the control fd


@POSIX
def test_detach_stdin_sentinel_gives_eof_and_private_cloexec_fd():
    saved = os.dup(0)
    reader, writer = os.pipe()
    try:
        os.dup2(reader, 0)
        ctl = scheduler.detach_stdin_sentinel()
        assert ctl is not None and ctl >= 3
        assert not os.get_inheritable(ctl)
        assert os.read(0, 1) == b""  # fd 0 is /dev/null now
        os.write(writer, b"x")
        assert os.read(ctl, 1) == b"x"  # the sentinel pipe moved to ctl intact
        os.close(ctl)
    finally:
        os.dup2(saved, 0)
        for fd in (saved, reader, writer):
            os.close(fd)


def _write_project(tmp_path, body):
    proj = tmp_path / "proj"
    (proj / "tests").mkdir(parents=True)
    (proj / "tests" / "test_target.py").write_text(textwrap.dedent(body))
    run_dir = tmp_path / "run"
    run_dir.mkdir()
    cfg = {
        "runDir": str(run_dir),
        "runId": "io1",
        "target": "tests/test_target.py::test_target",
        "projectRoot": str(proj),
        "seed": 1,
    }
    cfg_path = run_dir / "cfg.json"
    cfg_path.write_text(json.dumps(cfg))
    env = dict(os.environ)
    env.pop("REWIND_STDIN_SENTINEL", None)
    env.pop("PYTEST_ADDOPTS", None)
    env.update(
        REWIND_CONFIG=str(cfg_path),
        REWIND_PARENT_PID=str(os.getpid()),
        REWIND_UNMANAGED_BLOCK_MS="600000",
        PYTHONPATH=os.pathsep.join(p for p in (SRC, env.get("PYTHONPATH")) if p),
    )
    return proj, run_dir, env


def _spawn_like_runner(proj, env):
    # Same shape as rewind-core runner.rs: stdin is a pipe whose write end the parent keeps open and silent.
    return subprocess.Popen(
        [sys.executable, "-m", "rewindpy.worker"],
        cwd=proj,
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )


def _finish(proc, timeout):
    try:
        out, _ = proc.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        proc.kill()
        out, _ = proc.communicate()
        pytest.fail(f"worker hung:\n{out.decode(errors='replace')[-2000:]}")
    return out.decode(errors="replace")


@POSIX
def test_worker_target_reading_stdin_sees_eof(tmp_path):
    proj, run_dir, env = _write_project(
        tmp_path,
        """
        import os, subprocess, sys
        from rewindpy.scheduler import get_active_process_watchdog

        def test_target():
            assert sys.stdin.read() == ""
            assert sys.stdin is sys.__stdin__ and sys.stdin.fileno() == 0
            ctl = get_active_process_watchdog()._stdin_fd
            assert ctl is not None and ctl >= 3 and not os.get_inheritable(ctl)
            # A child spawned by the target inherits neither the sentinel fd nor a silent stdin pipe.
            child = subprocess.run(
                [sys.executable, "-c",
                 "import os, sys\\n"
                 "try:\\n    os.fstat(int(sys.argv[1])); print('LEAKED')\\n"
                 "except OSError:\\n    print('CLOSED')\\n"
                 "print('STDIN=' + repr(sys.stdin.read()))\\n",
                 str(ctl)],
                capture_output=True, text=True, timeout=20,
            )
            assert child.stdout.split() == ["CLOSED", "STDIN=''"], child.stdout + child.stderr
        """,
    )
    proc = _spawn_like_runner(proj, env)
    # Do not close proc.stdin before the worker finishes: the open, silent pipe is the point.
    try:
        proc.wait(timeout=30)
    except subprocess.TimeoutExpired:
        pass
    out = _finish(proc, 1)
    result = json.loads((run_dir / ".worker_result.json").read_text())
    assert result["status"] == "pass", (result, out)
    assert proc.returncode == 0, out


@POSIX
def test_worker_exits_when_parent_closes_sentinel(tmp_path):
    proj, run_dir, env = _write_project(
        tmp_path,
        """
        import os

        def test_target():
            print("READY", flush=True)
            r, w = os.pipe()
            os.read(r, 1)  # blocks natively until the process watchdog ends the worker
        """,
    )
    env["REWIND_WALL_TIMEOUT_MS"] = "600000"
    proc = _spawn_like_runner(proj, env)
    seen = b""
    with selectors.DefaultSelector() as sel:
        sel.register(proc.stdout, selectors.EVENT_READ)
        while b"READY" not in seen:
            if not sel.select(timeout=30):
                proc.kill()
                proc.communicate()
                pytest.fail(f"target never started: {seen!r}")
            chunk = os.read(proc.stdout.fileno(), 4096)
            if not chunk:
                break
            seen += chunk
    assert b"READY" in seen, seen
    assert proc.poll() is None
    proc.stdin.close()  # the parent's end of the liveness pipe goes away; the parent itself stays alive
    out = _finish(proc, 20)
    assert proc.returncode == 137, (proc.returncode, out)


# ---------------------------------------------------------------------------
# Part 2: TLS and SQLite never block natively while holding the scheduler turn.
# Every native wait below is also bounded by a real timeout, so a regression fails in seconds.
# ---------------------------------------------------------------------------

# Throwaway self-signed P-256 key and certificate for CN=localhost (test data, not a secret).
TEST_KEY_AND_CERT = """\
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgktoVda57B/0WTAIl
GFQpPOl1w9JVQmlFt2+sZ5FeWnuhRANCAARZWMlbjevKv0rRXYjhthU9gPK8SPHs
7WdbFj7gAvKHLOTXIOGzBQXi1xKyDhnPtSb4W70veEiq2OBnipM4Nhv+
-----END PRIVATE KEY-----
-----BEGIN CERTIFICATE-----
MIIBXTCCAQSgAwIBAgIUebF9ngq7uUmYjG37GQAv5VouX+EwCgYIKoZIzj0EAwIw
FDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTIxMzA5NDcwNVoYDzIxMjYxMTE5
MDk0NzA1WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjO
PQMBBwNCAARZWMlbjevKv0rRXYjhthU9gPK8SPHs7WdbFj7gAvKHLOTXIOGzBQXi
1xKyDhnPtSb4W70veEiq2OBnipM4Nhv+ozIwMDAdBgNVHQ4EFgQUr5P9/I7lZ/dN
3V/IQHjfR6Jt4eMwDwYDVR0TAQH/BAUwAwEB/zAKBggqhkjOPQQDAgNHADBEAiBI
Ew76ezkea85a7dJ34ey5td9HzVN3a8EmWkU9ML5NUAIgWGxGscuIKsTDGgoGhIw0
ZrwUfrewKMz8G2Maq+oGCfc=
-----END CERTIFICATE-----
"""

SEEDS = [(strategy, seed) for strategy in ("pct", "random") for seed in range(10)]


def _rewind(run_dir, **options):
    from rewindpy import runtime

    options.setdefault("max_steps", 20_000)
    options.setdefault("timeout_virtual_ns", 60_000_000_000)
    return runtime.RewindSession(run_dir=run_dir, suppress_exceptions=False, **options)


def _selector_yields(run_dir):
    return (Path(run_dir) / "events.jsonl").read_text().count('"op":"selector.yield"')


def _tls_contexts(tmp_path):
    import ssl

    pem = tmp_path / "key_and_cert.pem"
    if not pem.exists():
        pem.write_text(TEST_KEY_AND_CERT)
    server = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    server.load_cert_chain(str(pem))
    client = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    client.check_hostname = False
    client.verify_mode = ssl.CERT_NONE
    return server, client


def _tls_exchange(tmp_path):
    import socket
    import threading

    server_ctx, client_ctx = _tls_contexts(tmp_path)
    a, b = socket.socketpair()
    a.settimeout(5.0)
    b.settimeout(5.0)
    out = {}

    def server():
        try:
            with server_ctx.wrap_socket(a, server_side=True) as s:
                out["server_got"] = s.recv(100)
                s.sendall(b"pong")
        except Exception as exc:  # pragma: no cover - reported through the result
            out["server_error"] = repr(exc)

    t = threading.Thread(target=server)
    t.start()
    try:
        with client_ctx.wrap_socket(b, server_hostname="localhost") as c:
            c.sendall(b"ping")
            out["client_got"] = c.recv(100)
            out["client_timeout_restored"] = c.gettimeout()
    except Exception as exc:  # pragma: no cover - reported through the result
        out["client_error"] = repr(exc)
    t.join()
    return out


@POSIX
def test_tls_handshake_between_managed_threads_matches_cpython(tmp_path):
    expected = _tls_exchange(tmp_path)
    assert expected == {"server_got": b"ping", "client_got": b"pong", "client_timeout_restored": 5.0}
    for strategy, seed in SEEDS:
        run_dir = tmp_path / f"tls-{strategy}-{seed}"
        with _rewind(run_dir, strategy=strategy, seed=seed) as run:
            got = _tls_exchange(tmp_path)
        assert got == expected, (strategy, seed, got)
        assert run.result.status == "pass", (strategy, seed, run.result.failure)
    # Same seed, same execution.
    hashes = []
    for i in range(2):
        with _rewind(tmp_path / f"tls-again-{i}", strategy="pct", seed=3) as run:
            assert _tls_exchange(tmp_path) == expected
        hashes.append(run.result.event_hash)
    assert hashes[0] == hashes[1]


@POSIX
def test_tls_handshake_timeout_expires_in_virtual_time(tmp_path):
    import socket
    import threading
    import time

    _, client_ctx = _tls_contexts(tmp_path)
    a, b = socket.socketpair()
    b.settimeout(2.0)  # a regression waits these 2 s natively and fails the wall-time bound
    start = time.monotonic()
    with _rewind(tmp_path / "run") as run:
        release = threading.Event()
        seen = {}

        def silent_peer():
            release.wait()
            a.close()

        t = threading.Thread(target=silent_peer)
        t.start()
        t0 = run.scheduler.virtual_time_ns
        try:
            client_ctx.wrap_socket(b, server_hostname="localhost")
        except TimeoutError as exc:
            seen["error"] = exc
        seen["virtual_s"] = (run.scheduler.virtual_time_ns - t0) / 1e9
        seen["timeout_after"] = b.gettimeout()
        release.set()
        t.join()
    wall = time.monotonic() - start
    b.close()
    assert isinstance(seen.get("error"), TimeoutError), seen
    assert 2.0 <= seen["virtual_s"] < 3.0, seen
    assert seen["timeout_after"] == 2.0
    assert wall < 1.9, wall  # a native wait takes the full 2.0 s; anything under it is virtual
    assert run.result.status == "pass", run.result.failure


@POSIX
def test_tls_user_nonblocking_socket_keeps_native_want_errors(tmp_path):
    import socket
    import ssl
    import threading

    _, client_ctx = _tls_contexts(tmp_path)
    a, b = socket.socketpair()
    b.setblocking(False)
    release = threading.Event()
    with _rewind(tmp_path / "run"):
        t = threading.Thread(target=release.wait)
        t.start()
        c = client_ctx.wrap_socket(b, server_hostname="localhost", do_handshake_on_connect=False)
        with pytest.raises(ssl.SSLWantReadError):
            c.do_handshake()
        assert c.gettimeout() == 0.0
        release.set()
        t.join()
    c.close()
    a.close()


def _sqlite_exchange(db_path, timeout=1.0):
    import sqlite3
    import threading

    init = sqlite3.connect(db_path)
    init.execute("CREATE TABLE IF NOT EXISTS t(v TEXT)")
    init.execute("DELETE FROM t")
    init.commit()
    init.close()
    locked = threading.Event()
    errors = []

    def writer_a():
        c = sqlite3.connect(db_path, timeout=timeout, isolation_level=None)
        c.execute("BEGIN IMMEDIATE")
        c.execute("INSERT INTO t VALUES ('a')")
        locked.set()  # may be descheduled here, holding the write lock
        c.execute("COMMIT")
        c.close()

    def writer_b():
        locked.wait()
        c = sqlite3.connect(db_path, timeout=timeout)
        try:
            c.execute("INSERT INTO t VALUES ('b')")
            c.commit()
        except sqlite3.OperationalError as exc:
            errors.append(str(exc))
        c.close()

    threads = [threading.Thread(target=writer_a), threading.Thread(target=writer_b)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    c = sqlite3.connect(db_path)
    rows = sorted(r[0] for r in c.execute("SELECT v FROM t"))
    c.close()
    return rows, errors


def test_sqlite_lock_held_by_descheduled_thread_matches_cpython(tmp_path):
    expected = _sqlite_exchange(str(tmp_path / "plain.db"))
    assert expected == (["a", "b"], [])
    contended = 0
    for strategy, seed in SEEDS:
        run_dir = tmp_path / f"sql-{strategy}-{seed}"
        with _rewind(run_dir, strategy=strategy, seed=seed) as run:
            got = _sqlite_exchange(str(tmp_path / f"{strategy}-{seed}.db"))
        assert got == expected, (strategy, seed, got)
        assert run.result.status == "pass", (strategy, seed, run.result.failure)
        contended += _selector_yields(run_dir) > 0
    assert contended > 0  # some schedules really ran B while A held the lock
    hashes = []
    for i in range(2):
        with _rewind(tmp_path / f"sql-again-{i}", strategy="pct", seed=1) as run:
            assert _sqlite_exchange(str(tmp_path / f"again-{i}.db")) == expected
        hashes.append(run.result.event_hash)
    assert hashes[0] == hashes[1]


def test_sqlite_lock_never_released_times_out_in_virtual_time(tmp_path):
    import sqlite3
    import threading
    import time

    db_path = str(tmp_path / "held.db")
    init = sqlite3.connect(db_path)
    init.execute("CREATE TABLE t(v TEXT)")
    init.commit()
    init.close()
    start = time.monotonic()
    with _rewind(tmp_path / "run") as run:
        locked, release = threading.Event(), threading.Event()
        seen = {}

        def holder():
            c = sqlite3.connect(db_path, isolation_level=None)
            c.execute("BEGIN IMMEDIATE")
            c.execute("INSERT INTO t VALUES ('a')")
            locked.set()
            release.wait()
            c.execute("ROLLBACK")
            c.close()

        t = threading.Thread(target=holder)
        t.start()
        locked.wait()
        c = sqlite3.connect(db_path, timeout=3.0)  # a regression waits 3 s natively
        t0 = run.scheduler.virtual_time_ns
        try:
            c.execute("INSERT INTO t VALUES ('b')")
        except sqlite3.OperationalError as exc:
            seen["error"] = str(exc)
        seen["virtual_s"] = (run.scheduler.virtual_time_ns - t0) / 1e9
        c.close()
        release.set()
        t.join()
    wall = time.monotonic() - start
    assert seen.get("error") == "database is locked", seen
    assert 3.0 <= seen["virtual_s"] < 3.5, seen
    assert wall < 2.0, wall
    assert run.result.status == "pass", run.result.failure
