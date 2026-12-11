#!/usr/bin/env python3
"""Automated 10-probe regression suite for Rewind (Python, JVM, and harness).

Probes:
  Python (5):
    1. py_http_server_roundtrip
    2. py_http_server_async_wait
    3. py_subprocess_timeout_30
    4. py_multiprocessing_spawn_pool
    5. py_threadpoolexecutor
  JVM (4):
    6. jvm_chm_compute_if_absent
    7. jvm_synchronized_list_foreach
    8. jvm_http_server_roundtrip
    9. jvm_http_server_async_wait
  Harness (1):
    10. harness_stale_tmp_jar_ignored
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import textwrap
import time
from typing import Any, Callable, Sequence


@dataclass(frozen=True)
class ProbeSpec:
    """Metadata describing a single regression probe."""

    probe_id: str
    suite: str  # "python" | "jvm" | "harness"
    description: str
    expect_failure: bool = False


@dataclass(frozen=True)
class ProbeResult:
    """Outcome of executing a single regression probe."""

    probe_id: str
    suite: str
    passed: bool
    duration_s: float
    details: dict[str, Any]
    error: str | None = None


PROBE_SPECS: tuple[ProbeSpec, ...] = (
    ProbeSpec(
        probe_id="py_http_server_roundtrip",
        suite="python",
        description="Local HTTPServer daemon thread + urllib roundtrip passes all schedules",
    ),
    ProbeSpec(
        probe_id="py_http_server_async_wait",
        suite="python",
        description="HTTPServer async background worker race detected, replayed, and localized",
        expect_failure=True,
    ),
    ProbeSpec(
        probe_id="py_subprocess_timeout_30",
        suite="python",
        description="subprocess.run(..., timeout=30) completes cleanly across 30 seeds",
    ),
    ProbeSpec(
        probe_id="py_multiprocessing_spawn_pool",
        suite="python",
        description="multiprocessing spawn Pool completes with zero orphaned child PIDs",
    ),
    ProbeSpec(
        probe_id="py_threadpoolexecutor",
        suite="python",
        description="ThreadPoolExecutor future results succeed across 20 schedules",
    ),
    ProbeSpec(
        probe_id="jvm_chm_compute_if_absent",
        suite="jvm",
        description="ConcurrentHashMap.computeIfAbsent multi-step lambda across 2 threads",
    ),
    ProbeSpec(
        probe_id="jvm_synchronized_list_foreach",
        suite="jvm",
        description="Collections.synchronizedList concurrent forEach + add",
    ),
    ProbeSpec(
        probe_id="jvm_http_server_roundtrip",
        suite="jvm",
        description="com.sun.net.httpserver.HttpServer roundtrip via HttpURLConnection + HttpClient",
    ),
    ProbeSpec(
        probe_id="jvm_http_server_async_wait",
        suite="jvm",
        description="JVM HttpServer async background worker race detected, replayed, and rerun identically",
        expect_failure=True,
    ),
    ProbeSpec(
        probe_id="harness_stale_tmp_jar_ignored",
        suite="harness",
        description="Corrupt parent rewind-agent-all.jar files ignored during default agent resolution",
    ),
)

PROBE_BY_ID: dict[str, ProbeSpec] = {spec.probe_id: spec for spec in PROBE_SPECS}

PYTHON_PROBE_TESTS: dict[str, str] = {
    "py_http_server_roundtrip": textwrap.dedent(
        """\
        from __future__ import annotations

        import http.server
        import threading
        import urllib.request


        def test_py_http_server_roundtrip() -> None:
            ready = threading.Event()

            class Handler(http.server.BaseHTTPRequestHandler):
                def do_GET(self) -> None:
                    if self.path != "/ping":
                        self.send_response(404)
                        self.end_headers()
                        return
                    body = b"pong"
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    self.wfile.flush()

                def log_message(self, format: str, *args: object) -> None:
                    return

            server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
            port = server.server_address[1]

            def serve() -> None:
                ready.set()
                server.serve_forever(poll_interval=0.05)

            thread = threading.Thread(target=serve, daemon=True)
            thread.start()
            assert ready.wait(timeout=5.0)
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{port}/ping", timeout=5.0) as resp:
                    assert resp.status == 200
                    assert resp.read() == b"pong"
            finally:
                server.shutdown()
                server.server_close()
                thread.join(timeout=5.0)
        """
    ),
    "py_http_server_async_wait": textwrap.dedent(
        """\
        from __future__ import annotations

        import http.server
        import threading
        import urllib.request


        def test_py_http_server_async_wait() -> None:
            state = {"done": False, "steps": 0}
            workers: list[threading.Thread] = []
            ready = threading.Event()

            class Handler(http.server.BaseHTTPRequestHandler):
                def do_GET(self) -> None:
                    if self.path != "/work":
                        self.send_response(404)
                        self.end_headers()
                        return

                    def bg_worker() -> None:
                        for _ in range(10):
                            state["steps"] += 1
                        state["done"] = True

                    worker = threading.Thread(target=bg_worker)
                    workers.append(worker)
                    worker.start()

                    body = b"accepted"
                    self.send_response(202)
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    self.wfile.flush()

                def log_message(self, format: str, *args: object) -> None:
                    return

            server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
            port = server.server_address[1]

            def serve() -> None:
                ready.set()
                server.serve_forever(poll_interval=0.05)

            server_thread = threading.Thread(target=serve, daemon=True)
            server_thread.start()
            assert ready.wait(timeout=5.0)
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{port}/work", timeout=5.0) as resp:
                    assert resp.status == 202
                    assert resp.read() == b"accepted"
                assert state["done"] is True, "Async worker did not finish before client assertion"
            finally:
                server.shutdown()
                server.server_close()
                server_thread.join(timeout=5.0)
                for worker in workers:
                    worker.join(timeout=5.0)
        """
    ),
    "py_subprocess_timeout_30": textwrap.dedent(
        """\
        from __future__ import annotations

        import subprocess
        import sys


        def test_py_subprocess_timeout_30() -> None:
            proc = subprocess.run(
                [sys.executable, "-c", "import time; time.sleep(0.05); print('ok')"],
                timeout=30,
                capture_output=True,
                text=True,
                check=False,
            )
            assert proc.returncode == 0
            assert proc.stdout.strip() == "ok"
        """
    ),
    "py_multiprocessing_spawn_pool": textwrap.dedent(
        """\
        from __future__ import annotations

        import multiprocessing
        import os
        from pathlib import Path


        def _mp_square_record(args: tuple[str, int]) -> int:
            pid_dir_str, x = args
            pid_dir = Path(pid_dir_str)
            pid_dir.mkdir(parents=True, exist_ok=True)
            pid = os.getpid()
            (pid_dir / f"{pid}.pid").write_text(str(pid), encoding="utf-8")
            return x * x


        def test_py_multiprocessing_spawn_pool() -> None:
            pid_dir = str(Path(__file__).resolve().parent.parent / "mp_pids")
            ctx = multiprocessing.get_context("spawn")
            with ctx.Pool(2) as pool:
                res = pool.map(_mp_square_record, [(pid_dir, x) for x in (1, 2, 3, 4)])
            assert res == [1, 4, 9, 16]
        """
    ),
    "py_threadpoolexecutor": textwrap.dedent(
        """\
        from __future__ import annotations

        import concurrent.futures


        def _compute(n: int) -> int:
            total = 0
            for i in range(n + 1):
                total += i
            return total


        def test_py_threadpoolexecutor() -> None:
            with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
                futures = [pool.submit(_compute, i) for i in range(6)]
                results = [fut.result(timeout=5.0) for fut in futures]
            assert results == [0, 1, 3, 6, 10, 15]
        """
    ),
}

JVM_PROBE_SOURCES: dict[str, str] = {
    "ProbeJvmChmComputeIfAbsent": textwrap.dedent(
        """\
        import java.util.concurrent.ConcurrentHashMap;

        public class ProbeJvmChmComputeIfAbsent {
            private static int sharedCounter = 0;

            public static void main(String[] args) throws Exception {
                final ConcurrentHashMap<String, Integer> map = new ConcurrentHashMap<String, Integer>();

                Runnable task = new Runnable() {
                    @Override
                    public void run() {
                        map.computeIfAbsent("k", key -> {
                            int cur = sharedCounter;
                            int next = cur + 1;
                            sharedCounter = next;
                            return Integer.valueOf(next);
                        });
                        map.put("aux", Integer.valueOf(1));
                    }
                };

                Thread t1 = new Thread(task, "chm-worker-1");
                Thread t2 = new Thread(task, "chm-worker-2");
                t1.start();
                t2.start();
                t1.join();
                t2.join();

                Integer val = map.get("k");
                if (val == null || val.intValue() != 1 || sharedCounter != 1) {
                    throw new AssertionError("Expected map.get('k')==1 && sharedCounter==1, got val=" + val + ", sharedCounter=" + sharedCounter);
                }
                Integer aux = map.get("aux");
                if (aux == null || aux.intValue() != 1) {
                    throw new AssertionError("Expected map.get('aux')==1, got " + aux);
                }
            }
        }
        """
    ),
    "ProbeJvmSynchronizedListForEach": textwrap.dedent(
        """\
        import java.util.ArrayList;
        import java.util.Arrays;
        import java.util.Collections;
        import java.util.List;

        public class ProbeJvmSynchronizedListForEach {
            private static int sum = 0;

            public static void main(String[] args) throws Exception {
                final List<Integer> syncList = Collections.synchronizedList(
                    new ArrayList<Integer>(Arrays.asList(1, 2, 3))
                );

                Thread t1 = new Thread(new Runnable() {
                    @Override
                    public void run() {
                        syncList.forEach(x -> {
                            int cur = sum;
                            sum = cur + x.intValue();
                        });
                    }
                }, "synclist-foreach");

                Thread t2 = new Thread(new Runnable() {
                    @Override
                    public void run() {
                        syncList.add(Integer.valueOf(4));
                        if (syncList.size() < 3) {
                            throw new AssertionError("Expected syncList.size() >= 3, got " + syncList.size());
                        }
                    }
                }, "synclist-add");

                t1.start();
                t2.start();
                t1.join();
                t2.join();

                if (syncList.size() != 4) {
                    throw new AssertionError("Expected syncList.size() == 4, got " + syncList.size());
                }
                if (sum != 6 && sum != 10) {
                    throw new AssertionError("Expected sum in {6, 10}, got " + sum);
                }
            }
        }
        """
    ),
    "ProbeJvmHttpRoundtrip": textwrap.dedent(
        """\
        import com.sun.net.httpserver.HttpExchange;
        import com.sun.net.httpserver.HttpHandler;
        import com.sun.net.httpserver.HttpServer;
        import java.io.ByteArrayOutputStream;
        import java.io.IOException;
        import java.io.InputStream;
        import java.io.OutputStream;
        import java.net.HttpURLConnection;
        import java.net.InetSocketAddress;
        import java.net.URI;
        import java.net.URL;
        import java.net.http.HttpClient;
        import java.net.http.HttpRequest;
        import java.net.http.HttpResponse;
        import java.nio.charset.StandardCharsets;

        public class ProbeJvmHttpRoundtrip {
            private static String readAll(InputStream is) throws IOException {
                ByteArrayOutputStream out = new ByteArrayOutputStream();
                byte[] buf = new byte[256];
                int n;
                while ((n = is.read(buf)) != -1) {
                    out.write(buf, 0, n);
                }
                return new String(out.toByteArray(), StandardCharsets.UTF_8);
            }

            public static void main(String[] args) throws Exception {
                HttpServer server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
                server.createContext("/ping", new HttpHandler() {
                    @Override
                    public void handle(HttpExchange exchange) throws IOException {
                        byte[] body = "pong".getBytes(StandardCharsets.UTF_8);
                        exchange.sendResponseHeaders(200, body.length);
                        try (OutputStream os = exchange.getResponseBody()) {
                            os.write(body);
                        }
                    }
                });
                server.start();
                try {
                    int port = server.getAddress().getPort();
                    String endpoint = "http://127.0.0.1:" + port + "/ping";

                    HttpURLConnection conn = (HttpURLConnection) new URL(endpoint).openConnection();
                    conn.setRequestMethod("GET");
                    int code1 = conn.getResponseCode();
                    String body1;
                    try (InputStream is = conn.getInputStream()) {
                        body1 = readAll(is);
                    }
                    if (code1 != 200 || !"pong".equals(body1)) {
                        throw new AssertionError("HttpURLConnection mismatch: code=" + code1 + " body=" + body1);
                    }

                    HttpClient client = HttpClient.newHttpClient();
                    HttpRequest req = HttpRequest.newBuilder(URI.create(endpoint)).GET().build();
                    HttpResponse<String> resp = client.send(req, HttpResponse.BodyHandlers.ofString(StandardCharsets.UTF_8));
                    if (resp.statusCode() != 200 || !"pong".equals(resp.body())) {
                        throw new AssertionError("HttpClient mismatch: code=" + resp.statusCode() + " body=" + resp.body());
                    }
                } finally {
                    server.stop(0);
                }
            }
        }
        """
    ),
    "ProbeJvmHttpAsyncWait": textwrap.dedent(
        """\
        import com.sun.net.httpserver.HttpExchange;
        import com.sun.net.httpserver.HttpHandler;
        import com.sun.net.httpserver.HttpServer;
        import java.io.IOException;
        import java.io.OutputStream;
        import java.net.HttpURLConnection;
        import java.net.InetSocketAddress;
        import java.net.URL;
        import java.nio.charset.StandardCharsets;
        import java.util.ArrayList;
        import java.util.Collections;
        import java.util.List;

        public class ProbeJvmHttpAsyncWait {
            private static volatile boolean asyncCompleted = false;
            private static volatile int workCounter = 0;

            public static void main(String[] args) throws Exception {
                asyncCompleted = false;
                workCounter = 0;
                HttpServer server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
                final List<Thread> bgThreads = Collections.synchronizedList(new ArrayList<Thread>());
                server.createContext("/work", new HttpHandler() {
                    @Override
                    public void handle(HttpExchange exchange) throws IOException {
                        Thread bg = new Thread(new Runnable() {
                            @Override
                            public void run() {
                                for (int i = 0; i < 4; i++) {
                                    workCounter = workCounter + 1;
                                }
                                asyncCompleted = true;
                            }
                        }, "jvm-http-async-bg");
                        bgThreads.add(bg);
                        bg.start();

                        byte[] body = "accepted".getBytes(StandardCharsets.UTF_8);
                        exchange.sendResponseHeaders(202, body.length);
                        try (OutputStream os = exchange.getResponseBody()) {
                            os.write(body);
                        }
                    }
                });
                server.start();
                try {
                    int port = server.getAddress().getPort();
                    HttpURLConnection conn = (HttpURLConnection) new URL("http://127.0.0.1:" + port + "/work").openConnection();
                    conn.setRequestMethod("GET");
                    int status = conn.getResponseCode();
                    if (status != 202) {
                        throw new AssertionError("Expected HTTP 202, got " + status);
                    }
                    if (!asyncCompleted) {
                        throw new AssertionError("asyncCompleted was false immediately after HTTP 202");
                    }
                } finally {
                    server.stop(0);
                    synchronized (bgThreads) {
                        for (Thread bg : bgThreads) {
                            bg.join(5000);
                        }
                    }
                }
            }
        }
        """
    ),
    "StaleJarIgnoreProbe": textwrap.dedent(
        """\
        public class StaleJarIgnoreProbe {
            private static final Object LOCK = new Object();
            private static int counter = 0;

            public static void main(String[] args) throws Exception {
                Runnable task = new Runnable() {
                    @Override
                    public void run() {
                        for (int i = 0; i < 5; i++) {
                            synchronized (LOCK) {
                                counter++;
                            }
                        }
                    }
                };
                Thread t1 = new Thread(task, "stale-probe-1");
                Thread t2 = new Thread(task, "stale-probe-2");
                t1.start();
                t2.start();
                t1.join();
                t2.join();
                if (counter != 10) {
                    throw new AssertionError("Expected counter == 10, got " + counter);
                }
            }
        }
        """
    ),
}


def default_repo_root() -> Path:
    """Resolve repository root dynamically from this file's location."""
    return Path(__file__).resolve().parent.parent


def select_probes(suite: str) -> list[ProbeSpec]:
    """Select probes for the given suite ('all', 'python', or 'jvm')."""
    if suite == "all":
        return list(PROBE_SPECS)
    if suite == "python":
        return [s for s in PROBE_SPECS if s.suite in ("python", "harness")]
    if suite == "jvm":
        return [s for s in PROBE_SPECS if s.suite in ("jvm", "harness")]
    raise ValueError(f"Unknown suite {suite!r}; expected one of: all, python, jvm")


def find_rewind_binary(explicit: str | None, repo_root: Path | None = None) -> Path:
    """Resolve the rewind CLI binary path."""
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


PREFERRED_JDK_VERSIONS: tuple[int, ...] = (21, 17, 16, 25, 11)


def _default_jdk_roots() -> tuple[Path, ...]:
    """Return standard JDK install roots probed when JAVA_HOME/PATH javac fails."""
    return (
        Path("~/Library/Java/JavaVirtualMachines").expanduser(),
        Path("/Library/Java/JavaVirtualMachines"),
        Path("~/.gradle/jdks").expanduser(),
        Path("~/.sdkman/candidates/java").expanduser(),
        Path("/opt/homebrew/opt"),
        Path("/usr/lib/jvm"),
    )


def _parse_javac_major_version(output: str) -> int | None:
    """Parse major JDK version from `javac -version` output (e.g. 'javac 21.0.4' -> 21)."""
    match = re.search(r"\bjavac\s+(\d+)(?:\.(\d+))?", output)
    if not match:
        match = re.search(r"(\d+)(?:\.(\d+))?", output)
    if not match:
        return None
    major = int(match.group(1))
    if major == 1 and match.group(2) is not None:
        return int(match.group(2))
    return major


def _probe_javac_version(javac_path: Path) -> tuple[bool, int | None]:
    """Return (is_working, major_version) by executing `javac -version`."""
    try:
        proc = subprocess.run(
            [str(javac_path), "-version"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return False, None
    if proc.returncode != 0:
        return False, None
    combined = f"{proc.stdout}\n{proc.stderr}"
    return True, _parse_javac_major_version(combined)


def _build_java_env(
    base_env: dict[str, str],
    java_home: Path,
    java_bin_dir: Path,
) -> dict[str, str]:
    """Return a subprocess env copy with JAVA_HOME and java_bin_dir prepended to PATH."""
    env = dict(base_env)
    env["JAVA_HOME"] = str(java_home)
    bin_dir_str = str(java_bin_dir)
    existing_path = env.get("PATH", "")
    path_parts = [p for p in existing_path.split(os.pathsep) if p] if existing_path else []
    if not path_parts or path_parts[0] != bin_dir_str:
        env["PATH"] = os.pathsep.join([bin_dir_str, *[p for p in path_parts if p != bin_dir_str]])
    return env


def _iter_jdk_javac_candidates(roots: Sequence[Path]) -> list[tuple[int, Path]]:
    """Collect deduplicated (root_idx, resolved_javac) candidates under standard JDK roots."""
    seen: set[Path] = set()
    candidates: list[tuple[int, Path]] = []
    javac_names = ("javac", "javac.exe")

    def _maybe_add(root_idx: int, cand: Path) -> None:
        if cand.is_file() and os.access(cand, os.X_OK):
            resolved = cand.resolve()
            if resolved not in seen:
                seen.add(resolved)
                candidates.append((root_idx, resolved))

    def _add_jdk_dir(root_idx: int, jdk_dir: Path) -> None:
        for name in javac_names:
            _maybe_add(root_idx, jdk_dir / "bin" / name)
            _maybe_add(root_idx, jdk_dir / "Contents" / "Home" / "bin" / name)
            _maybe_add(
                root_idx,
                jdk_dir / "libexec" / "openjdk.jdk" / "Contents" / "Home" / "bin" / name,
            )

    for root_idx, root in enumerate(roots):
        if not root.is_dir():
            continue
        try:
            entries = sorted(root.iterdir())
        except OSError:
            continue
        for entry in entries:
            if not entry.is_dir():
                continue
            _add_jdk_dir(root_idx, entry)
            # Gradle toolchains (~/.gradle/jdks/<bundle>/<extracted_jdk>/...) have one extra dir level.
            if root.name == "jdks":
                try:
                    subentries = sorted(entry.iterdir())
                except OSError:
                    continue
                for sub in subentries:
                    if sub.is_dir():
                        _add_jdk_dir(root_idx, sub)

    return candidates


def _jdk_rank(major: int | None, root_idx: int, order_idx: int) -> tuple[int, int, int, int]:
    """Rank working JDKs preferring 21/17/16/25/11, then newer versions, then earlier roots."""
    if major in PREFERRED_JDK_VERSIONS:
        return (0, PREFERRED_JDK_VERSIONS.index(major), root_idx, order_idx)
    if major is not None:
        return (1, -major, root_idx, order_idx)
    return (2, 0, root_idx, order_idx)


def find_java_env(
    *,
    env: dict[str, str] | None = None,
    jdk_roots: Sequence[Path] | None = None,
) -> tuple[Path, dict[str, str]]:
    """Locate a working javac and return (javac_bin, env_with_java_home_and_path)."""
    base_env = dict(os.environ if env is None else env)

    java_home = base_env.get("JAVA_HOME", "").strip()
    if java_home:
        home_path = Path(java_home).expanduser()
        for name in ("javac", "javac.exe"):
            cand = home_path / "bin" / name
            if cand.is_file() and os.access(cand, os.X_OK):
                ok, _ = _probe_javac_version(cand)
                if ok:
                    resolved = cand.resolve()
                    return resolved, _build_java_env(base_env, home_path.resolve(), resolved.parent)

    from_path = shutil.which("javac", path=base_env.get("PATH"))
    if from_path:
        cand = Path(from_path)
        if cand.is_file() and os.access(cand, os.X_OK):
            resolved = cand.resolve()
            # On macOS, /usr/bin/javac is a launcher shim; setting JAVA_HOME=/usr breaks /usr/bin/java.
            if not (sys.platform == "darwin" and resolved.parent.parent == Path("/usr")):
                ok, _ = _probe_javac_version(cand)
                if ok:
                    return resolved, _build_java_env(
                        base_env, resolved.parent.parent, resolved.parent
                    )

    roots = tuple(jdk_roots) if jdk_roots is not None else _default_jdk_roots()
    best_rank: tuple[int, int, int, int] | None = None
    best_javac: Path | None = None
    for order_idx, (root_idx, cand) in enumerate(_iter_jdk_javac_candidates(roots)):
        ok, major = _probe_javac_version(cand)
        if not ok:
            continue
        rank = _jdk_rank(major, root_idx, order_idx)
        if best_rank is None or rank < best_rank:
            best_rank = rank
            best_javac = cand
            if major == PREFERRED_JDK_VERSIONS[0]:
                break

    if best_javac is not None:
        return best_javac, _build_java_env(
            base_env, best_javac.parent.parent, best_javac.parent
        )

    raise FileNotFoundError(
        "Could not locate a working 'javac' (javac -version == 0) via JAVA_HOME, PATH, "
        "or standard JDK install roots"
    )


def find_javac_binary() -> Path:
    """Locate a working javac via JAVA_HOME, PATH, or standard JDK install roots."""
    javac_bin, _ = find_java_env()
    return javac_bin


def _venv_python_path(venv_dir: Path) -> Path | None:
    """Return the python interpreter inside a virtualenv if present."""
    for rel in (Path("bin") / "python", Path("Scripts") / "python.exe"):
        cand = venv_dir / rel
        if cand.is_file():
            return cand
    return None


def resolve_python_flags(
    python_arg: str | None,
    venv_arg: str | None,
    repo_root: Path,
) -> list[str]:
    """Build optional --python / --venv CLI flags for rewind check/replay."""
    flags: list[str] = []
    if python_arg:
        flags.extend(["--python", str(Path(python_arg).expanduser())])
    if venv_arg:
        flags.extend(["--venv", str(Path(venv_arg).expanduser())])
    if flags:
        return flags

    example_venv = repo_root / "examples" / "py-uv-project" / ".venv"
    if _venv_python_path(example_venv) is not None:
        return ["--venv", str(example_venv)]

    if (
        importlib.util.find_spec("pytest") is not None
        and importlib.util.find_spec("rewindpy") is not None
    ):
        return ["--python", sys.executable]

    return []


def resolve_native_pytest_cmd(
    python_arg: str | None,
    venv_arg: str | None,
    repo_root: Path,
) -> list[str] | None:
    """Resolve an uninstrumented pytest command for baseline comparison runs."""
    if python_arg:
        return [str(Path(python_arg).expanduser()), "-m", "pytest"]
    if venv_arg:
        vpy = _venv_python_path(Path(venv_arg).expanduser())
        if vpy is not None:
            return [str(vpy), "-m", "pytest"]

    example_vpy = _venv_python_path(repo_root / "examples" / "py-uv-project" / ".venv")
    if example_vpy is not None:
        return [str(example_vpy), "-m", "pytest"]

    if importlib.util.find_spec("pytest") is not None:
        return [sys.executable, "-m", "pytest"]

    uv_bin = shutil.which("uv")
    if uv_bin:
        return [uv_bin, "run", "pytest"]

    return None


def materialize_python_project(
    project_dir: Path,
    repo_root: Path | None = None,
) -> Path:
    """Materialize a temporary pyproject.toml + pytest suite for the 5 Python probes."""
    project_dir.mkdir(parents=True, exist_ok=True)
    tests_dir = project_dir / "tests"
    tests_dir.mkdir(parents=True, exist_ok=True)
    (project_dir / "mp_pids").mkdir(parents=True, exist_ok=True)

    root = repo_root or default_repo_root()
    py_pkg_dir = root / "python"

    pyproject_lines = [
        "[project]",
        'name = "rewind-probe-suite"',
        'version = "0.1.0"',
        'requires-python = ">=3.10,<3.14"',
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

    # Do not set preempt_on so Rewind exercises its default behavior.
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

    for probe_id, source in PYTHON_PROBE_TESTS.items():
        (tests_dir / f"test_{probe_id}.py").write_text(source, encoding="utf-8")

    return project_dir


def materialize_and_compile_jvm_probes(
    src_dir: Path,
    classes_dir: Path,
    javac_bin: Path,
    class_names: Sequence[str] | None = None,
    env: dict[str, str] | None = None,
) -> Path:
    """Write and compile plain Java probe sources into classes_dir with javac -g."""
    src_dir.mkdir(parents=True, exist_ok=True)
    classes_dir.mkdir(parents=True, exist_ok=True)

    selected_names = list(class_names) if class_names is not None else list(JVM_PROBE_SOURCES.keys())
    java_files: list[str] = []
    for cls in selected_names:
        if cls not in JVM_PROBE_SOURCES:
            raise ValueError(f"Unknown JVM probe class: {cls}")
        src_path = src_dir / f"{cls}.java"
        src_path.write_text(JVM_PROBE_SOURCES[cls], encoding="utf-8")
        java_files.append(str(src_path))

    proc = subprocess.run(
        [str(javac_bin), "-g", "-d", str(classes_dir), *java_files],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        detail = proc.stderr.strip() or proc.stdout.strip() or f"exit={proc.returncode}"
        raise RuntimeError(f"javac compilation failed: {detail}")
    return classes_dir


def run_subprocess_json(
    cmd: Sequence[str],
    *,
    cwd: Path,
    env: dict[str, str] | None = None,
    timeout: int = 120,
) -> tuple[int, dict[str, Any] | None, str, str, str | None]:
    """Run a command and parse stdout as JSON; returns (rc, data, stdout, stderr, err)."""
    try:
        proc = subprocess.run(
            list(cmd),
            cwd=str(cwd),
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        return (
            -1,
            None,
            exc.stdout if isinstance(exc.stdout, str) else "",
            exc.stderr if isinstance(exc.stderr, str) else "",
            f"command timed out after {timeout}s: {' '.join(cmd)}",
        )

    raw = proc.stdout.strip()
    if not raw:
        detail = proc.stderr.strip() or f"exit={proc.returncode}"
        return (proc.returncode, None, proc.stdout, proc.stderr, f"empty JSON stdout ({detail})")
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError as exc:
        detail = proc.stderr.strip() or raw[:200]
        return (
            proc.returncode,
            None,
            proc.stdout,
            proc.stderr,
            f"invalid JSON stdout (exit={proc.returncode}): {exc}: {detail}",
        )
    if not isinstance(parsed, dict):
        return (
            proc.returncode,
            None,
            proc.stdout,
            proc.stderr,
            f"expected JSON object, got {type(parsed).__name__}",
        )
    return (proc.returncode, parsed, proc.stdout, proc.stderr, None)


def validate_run_record_invariants(
    rec: dict[str, Any],
    *,
    label: str,
    require_positive_steps: bool = True,
) -> list[str]:
    """Validate replayable, unmanagedThreadsObserved, and steps on a RunRecord dict."""
    errors: list[str] = []
    if rec.get("replayable", True) is not True:
        errors.append(f"{label}: replayable is {rec.get('replayable')!r} (expected True)")
    unmanaged = int(rec.get("unmanagedThreadsObserved", 0) or 0)
    if unmanaged != 0:
        errors.append(f"{label}: unmanagedThreadsObserved={unmanaged} (expected 0)")
    steps = int(rec.get("steps", 0) or 0)
    if require_positive_steps and steps <= 0:
        errors.append(f"{label}: steps={steps} (expected > 0)")
    return errors


def validate_passing_check_report(
    data: dict[str, Any],
    exit_code: int,
    *,
    expected_seeds: int,
    require_distinct: bool = True,
    require_positive_steps: bool = True,
    require_retained: bool = False,
) -> list[str]:
    """Verify CheckReport JSON invariants for a probe expected to pass all seeds."""
    errors: list[str] = []
    if exit_code != 0:
        errors.append(f"expected exit_code == 0, got {exit_code}")

    passed = int(data.get("passed", 0) or 0)
    failed = int(data.get("failed", 0) or 0)
    harness_errors = int(data.get("harnessErrors", 0) or 0)
    unmanaged = int(data.get("unmanagedThreadsObserved", 0) or 0)

    if passed != expected_seeds:
        errors.append(f"expected passed == {expected_seeds}, got {passed}")
    if failed != 0:
        errors.append(f"expected failed == 0, got {failed}")
    if harness_errors != 0:
        errors.append(f"expected harnessErrors == 0, got {harness_errors}")
    if unmanaged != 0:
        errors.append(f"expected unmanagedThreadsObserved == 0, got {unmanaged}")

    if require_distinct:
        distinct = int(data.get("distinctSchedules", 0) or 0)
        if distinct <= 0:
            errors.append(f"expected distinctSchedules > 0, got {distinct}")

    if require_positive_steps:
        zero_step = int(data.get("zeroStepRuns", 0) or 0)
        if zero_step != 0:
            errors.append(f"expected zeroStepRuns == 0, got {zero_step}")

    retained = data.get("retainedPassing")
    if retained is None:
        retained = []
    if not isinstance(retained, list):
        errors.append("retainedPassing is not a list")
        return errors

    if require_retained and len(retained) == 0:
        errors.append("expected at least 1 record in retainedPassing")

    for idx, rec in enumerate(retained):
        if isinstance(rec, dict):
            errors.extend(
                validate_run_record_invariants(
                    rec,
                    label=f"retainedPassing[{idx}]",
                    require_positive_steps=require_positive_steps,
                )
            )
        else:
            errors.append(f"retainedPassing[{idx}] is not an object")
    return errors


def validate_failing_check_report(
    data: dict[str, Any],
    exit_code: int,
) -> tuple[list[str], dict[str, Any] | None]:
    """Verify CheckReport JSON invariants for a probe expected to reproduce a failure."""
    errors: list[str] = []
    if exit_code == 0:
        errors.append("expected non-zero exit_code for failing probe, got 0")

    failed = int(data.get("failed", 0) or 0)
    harness_errors = int(data.get("harnessErrors", 0) or 0)
    unmanaged = int(data.get("unmanagedThreadsObserved", 0) or 0)

    if failed < 1:
        errors.append(f"expected failed >= 1, got {failed}")
    if harness_errors != 0:
        errors.append(f"expected harnessErrors == 0, got {harness_errors}")
    if unmanaged != 0:
        errors.append(f"expected unmanagedThreadsObserved == 0, got {unmanaged}")

    first_failure = data.get("firstFailure")
    if not isinstance(first_failure, dict):
        errors.append("firstFailure missing or not an object")
        return errors, None

    errors.extend(
        validate_run_record_invariants(
            first_failure, label="firstFailure", require_positive_steps=True
        )
    )
    if not first_failure.get("runId"):
        errors.append("firstFailure.runId is missing")
    if not first_failure.get("eventHash"):
        errors.append("firstFailure.eventHash is missing")

    failed_runs = data.get("failedRuns") or []
    if isinstance(failed_runs, list):
        for idx, rec in enumerate(failed_runs):
            if isinstance(rec, dict):
                errors.extend(
                    validate_run_record_invariants(
                        rec, label=f"failedRuns[{idx}]", require_positive_steps=True
                    )
                )
    return errors, first_failure


def verify_replay_parity(
    *,
    rewind_bin: Path,
    cwd: Path,
    store_dir: Path,
    first_failure: dict[str, Any],
    extra_flags: Sequence[str] = (),
    check_status: bool = False,
    env: dict[str, str] | None = None,
) -> tuple[list[str], dict[str, Any] | None]:
    """Run rewind replay --json and verify exact eventHash/parentRunId parity."""
    run_id = str(first_failure["runId"])
    cmd = [
        str(rewind_bin),
        "replay",
        "--store",
        str(store_dir),
        "--json",
        *extra_flags,
        run_id,
    ]
    rc, data, _stdout, _stderr, parse_err = run_subprocess_json(cmd, cwd=cwd, env=env, timeout=120)
    if parse_err or data is None:
        return [f"replay failed: {parse_err}"], None

    errors: list[str] = []
    if rc != 0:
        errors.append(f"replay exited {rc} (expected 0)")
    if data.get("identical") is not True:
        errors.append(f"replay identical={data.get('identical')!r} (expected True)")
    if data.get("parentRunId") != run_id:
        errors.append(f"replay parentRunId={data.get('parentRunId')!r} != {run_id!r}")

    run_obj = data.get("run")
    if not isinstance(run_obj, dict):
        errors.append("replay run object missing")
        return errors, data

    if run_obj.get("eventHash") != first_failure.get("eventHash"):
        errors.append(
            f"replay eventHash {run_obj.get('eventHash')!r} != firstFailure {first_failure.get('eventHash')!r}"
        )
    if check_status and run_obj.get("status") != first_failure.get("status"):
        errors.append(
            f"replay status {run_obj.get('status')!r} != firstFailure {first_failure.get('status')!r}"
        )
    errors.extend(validate_run_record_invariants(run_obj, label="replay.run", require_positive_steps=True))
    return errors, data


def verify_localization_and_where(
    *,
    rewind_bin: Path,
    cwd: Path,
    store_dir: Path,
    check_data: dict[str, Any],
    first_failure: dict[str, Any],
    expected_file_substr: str,
) -> tuple[list[str], dict[str, Any]]:
    """Verify analysis decidingStep/decidingRange, location reference, and rewind where."""
    errors: list[str] = []
    meta: dict[str, Any] = {}

    analysis = check_data.get("analysis")
    if not isinstance(analysis, dict):
        errors.append("analysis missing or not an object")
        return errors, meta

    deciding_step = analysis.get("decidingStep")
    deciding_range = analysis.get("decidingRange")
    meta["decidingStep"] = deciding_step
    meta["decidingRange"] = deciding_range

    target_step: int | None = None
    if isinstance(deciding_step, int) and not isinstance(deciding_step, bool):
        if deciding_step <= 0:
            errors.append(f"analysis.decidingStep={deciding_step} (expected > 0)")
        else:
            target_step = deciding_step
    elif isinstance(deciding_range, list) and len(deciding_range) >= 1:
        lo = int(deciding_range[0])
        if lo <= 0:
            errors.append(f"analysis.decidingRange={deciding_range} starts at <= 0")
        else:
            target_step = lo
    else:
        errors.append("analysis missing both decidingStep and decidingRange")

    deciding_event = analysis.get("decidingEvent")
    deciding_loc = deciding_event.get("loc", "") if isinstance(deciding_event, dict) else ""
    failure_obj = first_failure.get("failure")
    failure_file = ""
    if isinstance(failure_obj, dict):
        loc_obj = failure_obj.get("location")
        if isinstance(loc_obj, dict):
            failure_file = str(loc_obj.get("file", ""))

    if expected_file_substr not in str(deciding_loc) and expected_file_substr not in failure_file:
        errors.append(
            f"expected location referencing {expected_file_substr!r}, got decidingEvent.loc={deciding_loc!r}, "
            f"failure.location.file={failure_file!r}"
        )

    if target_step is not None:
        cmd = [
            str(rewind_bin),
            "where",
            str(first_failure["runId"]),
            "--step",
            str(target_step),
            "--store",
            str(store_dir),
            "--json",
        ]
        rc, where_data, _stdout, _stderr, parse_err = run_subprocess_json(cmd, cwd=cwd, timeout=60)
        if parse_err or where_data is None:
            errors.append(f"rewind where failed: {parse_err}")
        else:
            if rc != 0:
                errors.append(f"rewind where exited {rc} (expected 0)")
            if where_data.get("step") != target_step:
                errors.append(
                    f"rewind where returned step={where_data.get('step')!r}, expected {target_step}"
                )
            meta["whereStep"] = where_data.get("step")

    return errors, meta


def _build_python_check_cmd(
    *,
    rewind_bin: Path,
    store_dir: Path,
    seeds: int,
    jobs: int,
    python_flags: Sequence[str],
    target: str,
) -> list[str]:
    return [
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
        target,
    ]


def _build_jvm_check_cmd(
    *,
    rewind_bin: Path,
    classes_dir: Path,
    store_dir: Path,
    seeds: int,
    jobs: int,
    target: str,
    agent_jar: Path | None = None,
    seed: int | None = None,
    strategy: str | None = None,
    json_mode: bool = True,
) -> list[str]:
    cmd: list[str] = [
        str(rewind_bin),
        "check",
        "--runtime",
        "jvm",
        "--no-cache",
        "--cp",
        str(classes_dir),
        "--store",
        str(store_dir),
        "--seeds",
        str(seeds),
        "--jobs",
        str(jobs),
    ]
    if seed is not None:
        cmd.extend(["--seed", str(seed)])
    if strategy:
        cmd.extend(["--strategy", str(strategy)])
    if agent_jar is not None:
        cmd.extend(["--agent-jar", str(agent_jar)])
    if json_mode:
        cmd.append("--json")
    cmd.append(target)
    return cmd


def _run_simple_passing_py_probe(
    *,
    probe_id: str,
    seeds: int,
    require_distinct: bool,
    require_positive_steps: bool,
    require_retained: bool,
    rewind_bin: Path,
    project_dir: Path,
    store_root: Path,
    jobs: int,
    python_flags: Sequence[str],
) -> ProbeResult:
    t0 = time.monotonic()
    store_dir = store_root / probe_id
    target = f"tests/test_{probe_id}.py::test_{probe_id}"
    cmd = _build_python_check_cmd(
        rewind_bin=rewind_bin,
        store_dir=store_dir,
        seeds=seeds,
        jobs=jobs,
        python_flags=python_flags,
        target=target,
    )
    rc, data, _stdout, _stderr, parse_err = run_subprocess_json(cmd, cwd=project_dir, timeout=120)
    duration_s = round(time.monotonic() - t0, 3)

    if parse_err or data is None:
        return ProbeResult(probe_id, "python", False, duration_s, {}, parse_err)

    errors = validate_passing_check_report(
        data,
        rc,
        expected_seeds=seeds,
        require_distinct=require_distinct,
        require_positive_steps=require_positive_steps,
        require_retained=require_retained,
    )
    details = {
        "passed": data.get("passed"),
        "failed": data.get("failed"),
        "harnessErrors": data.get("harnessErrors"),
        "distinctSchedules": data.get("distinctSchedules"),
        "zeroStepRuns": data.get("zeroStepRuns"),
    }
    return ProbeResult(
        probe_id=probe_id,
        suite="python",
        passed=len(errors) == 0,
        duration_s=duration_s,
        details=details,
        error="; ".join(errors) if errors else None,
    )


def _run_py_http_server_async_wait(
    *,
    rewind_bin: Path,
    project_dir: Path,
    store_root: Path,
    jobs: int,
    python_flags: Sequence[str],
    native_pytest_cmd: Sequence[str] | None,
) -> ProbeResult:
    t0 = time.monotonic()
    probe_id = "py_http_server_async_wait"
    store_dir = store_root / probe_id
    target = f"tests/test_{probe_id}.py::test_{probe_id}"

    native_runs = 10
    native_failed: int | None = None
    if native_pytest_cmd is not None:
        fail_count = 0
        for _ in range(native_runs):
            p = subprocess.run(
                [*native_pytest_cmd, "-q", target],
                cwd=str(project_dir),
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            if p.returncode != 0:
                fail_count += 1
        native_failed = fail_count

    cmd = _build_python_check_cmd(
        rewind_bin=rewind_bin,
        store_dir=store_dir,
        seeds=20,
        jobs=jobs,
        python_flags=python_flags,
        target=target,
    )
    rc, data, _stdout, _stderr, parse_err = run_subprocess_json(cmd, cwd=project_dir, timeout=120)
    if parse_err or data is None:
        return ProbeResult(
            probe_id,
            "python",
            False,
            round(time.monotonic() - t0, 3),
            {"native_runs": native_runs, "native_failed": native_failed},
            parse_err,
        )

    errors, first_failure = validate_failing_check_report(data, rc)
    details: dict[str, Any] = {
        "native_runs": native_runs,
        "native_failed": native_failed,
        "passed": data.get("passed"),
        "failed": data.get("failed"),
        "harnessErrors": data.get("harnessErrors"),
        "distinctSchedules": data.get("distinctSchedules"),
    }

    if first_failure is not None:
        details["firstFailureRunId"] = first_failure.get("runId")
        details["firstFailureSeed"] = first_failure.get("seed")
        replay_errs, _ = verify_replay_parity(
            rewind_bin=rewind_bin,
            cwd=project_dir,
            store_dir=store_dir,
            first_failure=first_failure,
            extra_flags=python_flags,
            check_status=False,
        )
        errors.extend(replay_errs)

        loc_errs, loc_meta = verify_localization_and_where(
            rewind_bin=rewind_bin,
            cwd=project_dir,
            store_dir=store_dir,
            check_data=data,
            first_failure=first_failure,
            expected_file_substr=f"test_{probe_id}.py",
        )
        errors.extend(loc_errs)
        details.update(loc_meta)

    duration_s = round(time.monotonic() - t0, 3)
    return ProbeResult(
        probe_id=probe_id,
        suite="python",
        passed=len(errors) == 0,
        duration_s=duration_s,
        details=details,
        error="; ".join(errors) if errors else None,
    )


def _check_pids_reaped(pids: Sequence[int], timeout_s: float = 2.0) -> list[int]:
    """Poll up to timeout_s for all child PIDs to exit; returns list of still-alive PIDs."""
    deadline = time.monotonic() + timeout_s
    remaining = set(pids)
    while remaining:
        still_alive: set[int] = set()
        for pid in remaining:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                continue
            except PermissionError:
                # Process exists under another owner; treat as alive.
                still_alive.add(pid)
            else:
                still_alive.add(pid)
        if not still_alive:
            return []
        if time.monotonic() >= deadline:
            return sorted(still_alive)
        remaining = still_alive
        time.sleep(0.05)
    return []


def _run_py_multiprocessing_spawn_pool(
    *,
    rewind_bin: Path,
    project_dir: Path,
    store_root: Path,
    jobs: int,
    python_flags: Sequence[str],
) -> ProbeResult:
    t0 = time.monotonic()
    probe_id = "py_multiprocessing_spawn_pool"
    store_dir = store_root / probe_id
    pid_dir = project_dir / "mp_pids"
    pid_dir.mkdir(parents=True, exist_ok=True)
    for stale in pid_dir.glob("*.pid"):
        stale.unlink(missing_ok=True)

    target = f"tests/test_{probe_id}.py::test_{probe_id}"
    cmd = _build_python_check_cmd(
        rewind_bin=rewind_bin,
        store_dir=store_dir,
        seeds=10,
        jobs=jobs,
        python_flags=python_flags,
        target=target,
    )
    rc, data, _stdout, _stderr, parse_err = run_subprocess_json(cmd, cwd=project_dir, timeout=120)
    if parse_err or data is None:
        return ProbeResult(
            probe_id, "python", False, round(time.monotonic() - t0, 3), {}, parse_err
        )

    errors = validate_passing_check_report(
        data,
        rc,
        expected_seeds=10,
        require_distinct=False,
        require_positive_steps=False,
        require_retained=False,
    )

    recorded_pids: list[int] = []
    for pid_file in sorted(pid_dir.glob("*.pid")):
        try:
            recorded_pids.append(int(pid_file.read_text(encoding="utf-8").strip()))
        except ValueError:
            errors.append(f"invalid pid marker file: {pid_file.name}")

    if len(recorded_pids) < 1:
        errors.append("expected >= 1 child PID recorded in mp_pids, found 0")

    orphaned = _check_pids_reaped(recorded_pids, timeout_s=2.0) if recorded_pids else []
    if orphaned:
        errors.append(f"orphaned multiprocessing child PIDs still alive: {orphaned}")

    duration_s = round(time.monotonic() - t0, 3)
    return ProbeResult(
        probe_id=probe_id,
        suite="python",
        passed=len(errors) == 0,
        duration_s=duration_s,
        details={
            "passed": data.get("passed"),
            "failed": data.get("failed"),
            "harnessErrors": data.get("harnessErrors"),
            "capturedChildPids": len(recorded_pids),
            "orphanedPids": orphaned,
        },
        error="; ".join(errors) if errors else None,
    )


def _run_simple_passing_jvm_probe(
    *,
    probe_id: str,
    class_name: str,
    seeds: int,
    rewind_bin: Path,
    classes_dir: Path,
    cwd: Path,
    store_root: Path,
    jobs: int,
    agent_jar: Path | None,
    env: dict[str, str] | None = None,
) -> ProbeResult:
    t0 = time.monotonic()
    store_dir = store_root / probe_id
    cmd = _build_jvm_check_cmd(
        rewind_bin=rewind_bin,
        classes_dir=classes_dir,
        store_dir=store_dir,
        seeds=seeds,
        jobs=jobs,
        target=class_name,
        agent_jar=agent_jar,
        json_mode=True,
    )
    rc, data, _stdout, _stderr, parse_err = run_subprocess_json(cmd, cwd=cwd, env=env, timeout=120)
    duration_s = round(time.monotonic() - t0, 3)

    if parse_err or data is None:
        return ProbeResult(probe_id, "jvm", False, duration_s, {}, parse_err)

    errors = validate_passing_check_report(
        data,
        rc,
        expected_seeds=seeds,
        require_distinct=True,
        require_positive_steps=True,
        require_retained=True,
    )
    return ProbeResult(
        probe_id=probe_id,
        suite="jvm",
        passed=len(errors) == 0,
        duration_s=duration_s,
        details={
            "passed": data.get("passed"),
            "failed": data.get("failed"),
            "harnessErrors": data.get("harnessErrors"),
            "distinctSchedules": data.get("distinctSchedules"),
            "zeroStepRuns": data.get("zeroStepRuns"),
        },
        error="; ".join(errors) if errors else None,
    )


def _run_jvm_http_server_async_wait(
    *,
    rewind_bin: Path,
    classes_dir: Path,
    cwd: Path,
    store_root: Path,
    jobs: int,
    agent_jar: Path | None,
    env: dict[str, str] | None = None,
) -> ProbeResult:
    t0 = time.monotonic()
    probe_id = "jvm_http_server_async_wait"
    store_dir = store_root / probe_id
    cmd = _build_jvm_check_cmd(
        rewind_bin=rewind_bin,
        classes_dir=classes_dir,
        store_dir=store_dir,
        seeds=25,
        jobs=jobs,
        target="ProbeJvmHttpAsyncWait",
        agent_jar=agent_jar,
        json_mode=True,
    )
    rc, data, _stdout, _stderr, parse_err = run_subprocess_json(cmd, cwd=cwd, env=env, timeout=120)
    if parse_err or data is None:
        return ProbeResult(probe_id, "jvm", False, round(time.monotonic() - t0, 3), {}, parse_err)

    errors, first_failure = validate_failing_check_report(data, rc)
    details: dict[str, Any] = {
        "passed": data.get("passed"),
        "failed": data.get("failed"),
        "harnessErrors": data.get("harnessErrors"),
        "distinctSchedules": data.get("distinctSchedules"),
    }

    if first_failure is not None:
        details["firstFailureRunId"] = first_failure.get("runId")
        details["firstFailureSeed"] = first_failure.get("seed")
        details["firstFailureEventHash"] = first_failure.get("eventHash")

        replay_flags: list[str] = ["--cp", str(classes_dir)]
        if agent_jar is not None:
            replay_flags.extend(["--agent-jar", str(agent_jar)])

        replay_errs, _ = verify_replay_parity(
            rewind_bin=rewind_bin,
            cwd=cwd,
            store_dir=store_dir,
            first_failure=first_failure,
            extra_flags=replay_flags,
            check_status=True,
            env=env,
        )
        errors.extend(replay_errs)

        fail_seed = int(first_failure["seed"])
        rerun_seeds = max(1, fail_seed + 1)
        rerun_json_cmd = _build_jvm_check_cmd(
            rewind_bin=rewind_bin,
            classes_dir=classes_dir,
            store_dir=store_root / f"{probe_id}_rerun_json",
            seeds=rerun_seeds,
            jobs=1,
            target="ProbeJvmHttpAsyncWait",
            agent_jar=agent_jar,
            seed=0,
            json_mode=True,
        )
        r_rc, r_data, _r_out, _r_err, r_parse_err = run_subprocess_json(
            rerun_json_cmd, cwd=cwd, env=env, timeout=120
        )
        if r_parse_err or r_data is None:
            errors.append(f"deterministic JSON rerun failed: {r_parse_err}")
        else:
            if r_rc == 0:
                errors.append("deterministic JSON rerun exited 0 (expected non-zero)")
            r_ff = r_data.get("firstFailure")
            if not isinstance(r_ff, dict):
                errors.append("deterministic JSON rerun missing firstFailure")
            else:
                if r_ff.get("eventHash") != first_failure.get("eventHash"):
                    errors.append(
                        f"deterministic rerun eventHash {r_ff.get('eventHash')!r} != "
                        f"{first_failure.get('eventHash')!r}"
                    )
                if int(r_ff.get("steps", 0) or 0) <= 0:
                    errors.append(f"deterministic rerun steps={r_ff.get('steps')} (expected > 0)")
                details["rerunEventHash"] = r_ff.get("eventHash")

        rerun_text_cmd = _build_jvm_check_cmd(
            rewind_bin=rewind_bin,
            classes_dir=classes_dir,
            store_dir=store_root / f"{probe_id}_rerun_text",
            seeds=rerun_seeds,
            jobs=1,
            target="ProbeJvmHttpAsyncWait",
            agent_jar=agent_jar,
            seed=0,
            json_mode=False,
        )
        try:
            text_proc = subprocess.run(
                rerun_text_cmd,
                cwd=str(cwd),
                env=env,
                capture_output=True,
                text=True,
                timeout=120,
                check=False,
            )
        except subprocess.TimeoutExpired:
            errors.append("deterministic plain-text rerun timed out after 120s")
        else:
            if text_proc.returncode == 0:
                errors.append("deterministic plain-text rerun exited 0 (expected non-zero)")
            combined_text = (text_proc.stdout + "\n" + text_proc.stderr).lower()
            if "step 0 decides it" in combined_text:
                errors.append("plain-text output unexpectedly contained 'step 0 decides it'")

    duration_s = round(time.monotonic() - t0, 3)
    return ProbeResult(
        probe_id=probe_id,
        suite="jvm",
        passed=len(errors) == 0,
        duration_s=duration_s,
        details=details,
        error="; ".join(errors) if errors else None,
    )


def _run_harness_stale_tmp_jar_ignored(
    *,
    rewind_bin: Path,
    javac_bin: Path,
    tmp_root: Path,
    jobs: int,
    java_env: dict[str, str] | None = None,
) -> ProbeResult:
    t0 = time.monotonic()
    probe_id = "harness_stale_tmp_jar_ignored"
    stale_parent = tmp_root / "stale_parent"
    stale_parent.mkdir(parents=True, exist_ok=True)

    corrupt_bytes = b"NOT_A_VALID_JAR_CORRUPT_STALE_AGENT_BYTES\n"
    stale_top = stale_parent / "rewind-agent-all.jar"
    stale_nested = stale_parent / "java" / "rewind-agent" / "build" / "libs" / "rewind-agent-all.jar"
    stale_nested.parent.mkdir(parents=True, exist_ok=True)
    stale_top.write_bytes(corrupt_bytes)
    stale_nested.write_bytes(corrupt_bytes)

    ws = stale_parent / "ws"
    src_dir = ws / "src"
    classes_dir = ws / "classes"
    store_dir = ws / "store"
    ws.mkdir(parents=True, exist_ok=True)

    materialize_and_compile_jvm_probes(
        src_dir, classes_dir, javac_bin, class_names=("StaleJarIgnoreProbe",), env=java_env
    )

    env = dict(java_env) if java_env is not None else dict(os.environ)
    env.pop("REWIND_AGENT_JAR", None)

    # Deliberately omit --agent-jar to exercise default agent resolution.
    cmd = _build_jvm_check_cmd(
        rewind_bin=rewind_bin,
        classes_dir=classes_dir,
        store_dir=store_dir,
        seeds=5,
        jobs=jobs,
        target="StaleJarIgnoreProbe",
        agent_jar=None,
        json_mode=True,
    )
    rc, data, _stdout, _stderr, parse_err = run_subprocess_json(
        cmd, cwd=ws, env=env, timeout=120
    )
    duration_s = round(time.monotonic() - t0, 3)

    if parse_err or data is None:
        return ProbeResult(probe_id, "harness", False, duration_s, {}, parse_err)

    errors = validate_passing_check_report(
        data,
        rc,
        expected_seeds=5,
        require_distinct=False,
        require_positive_steps=True,
        require_retained=True,
    )
    return ProbeResult(
        probe_id=probe_id,
        suite="harness",
        passed=len(errors) == 0,
        duration_s=duration_s,
        details={
            "passed": data.get("passed"),
            "failed": data.get("failed"),
            "harnessErrors": data.get("harnessErrors"),
            "zeroStepRuns": data.get("zeroStepRuns"),
        },
        error="; ".join(errors) if errors else None,
    )


def run_probe_suite(
    *,
    suite: str,
    rewind_bin: Path,
    jobs: int,
    agent_jar: Path | None = None,
    python_arg: str | None = None,
    venv_arg: str | None = None,
    keep_temp: bool = False,
    repo_root: Path | None = None,
) -> list[ProbeResult]:
    """Execute all selected probes inside an isolated temporary workspace."""
    root = repo_root or default_repo_root()
    selected = select_probes(suite)
    selected_ids = {s.probe_id for s in selected}

    needs_python = any(s.suite == "python" for s in selected)
    needs_jvm = any(s.suite == "jvm" for s in selected)
    needs_harness = "harness_stale_tmp_jar_ignored" in selected_ids

    python_flags = resolve_python_flags(python_arg, venv_arg, root) if needs_python else []
    native_pytest_cmd = (
        resolve_native_pytest_cmd(python_arg, venv_arg, root)
        if "py_http_server_async_wait" in selected_ids
        else None
    )
    javac_bin: Path | None = None
    java_env: dict[str, str] | None = None
    javac_error: str | None = None
    if needs_jvm or needs_harness:
        try:
            javac_bin, java_env = find_java_env()
        except FileNotFoundError as exc:
            javac_error = str(exc)

    tmp_dir = Path(tempfile.mkdtemp(prefix="rewind-probe-suite-"))
    results_by_id: dict[str, ProbeResult] = {}

    try:
        store_root = tmp_dir / "stores"
        store_root.mkdir(parents=True, exist_ok=True)

        if needs_python:
            py_project_dir = materialize_python_project(tmp_dir / "py_project", repo_root=root)

            py_runners: dict[str, Callable[[], ProbeResult]] = {
                "py_http_server_roundtrip": lambda: _run_simple_passing_py_probe(
                    probe_id="py_http_server_roundtrip",
                    seeds=10,
                    require_distinct=True,
                    require_positive_steps=True,
                    require_retained=True,
                    rewind_bin=rewind_bin,
                    project_dir=py_project_dir,
                    store_root=store_root,
                    jobs=jobs,
                    python_flags=python_flags,
                ),
                "py_http_server_async_wait": lambda: _run_py_http_server_async_wait(
                    rewind_bin=rewind_bin,
                    project_dir=py_project_dir,
                    store_root=store_root,
                    jobs=jobs,
                    python_flags=python_flags,
                    native_pytest_cmd=native_pytest_cmd,
                ),
                "py_subprocess_timeout_30": lambda: _run_simple_passing_py_probe(
                    probe_id="py_subprocess_timeout_30",
                    seeds=30,
                    require_distinct=False,
                    require_positive_steps=False,
                    require_retained=False,
                    rewind_bin=rewind_bin,
                    project_dir=py_project_dir,
                    store_root=store_root,
                    jobs=jobs,
                    python_flags=python_flags,
                ),
                "py_multiprocessing_spawn_pool": lambda: _run_py_multiprocessing_spawn_pool(
                    rewind_bin=rewind_bin,
                    project_dir=py_project_dir,
                    store_root=store_root,
                    jobs=jobs,
                    python_flags=python_flags,
                ),
                "py_threadpoolexecutor": lambda: _run_simple_passing_py_probe(
                    probe_id="py_threadpoolexecutor",
                    seeds=20,
                    require_distinct=True,
                    require_positive_steps=True,
                    require_retained=True,
                    rewind_bin=rewind_bin,
                    project_dir=py_project_dir,
                    store_root=store_root,
                    jobs=jobs,
                    python_flags=python_flags,
                ),
            }
            for spec in selected:
                if spec.suite == "python":
                    results_by_id[spec.probe_id] = py_runners[spec.probe_id]()

        if needs_jvm:
            jvm_ws = tmp_dir / "jvm_ws"
            jvm_ws.mkdir(parents=True, exist_ok=True)
            classes_dir: Path | None = None
            jvm_compile_error = javac_error
            if jvm_compile_error is None:
                assert javac_bin is not None
                try:
                    classes_dir = materialize_and_compile_jvm_probes(
                        jvm_ws / "src",
                        jvm_ws / "classes",
                        javac_bin,
                        class_names=(
                            "ProbeJvmChmComputeIfAbsent",
                            "ProbeJvmSynchronizedListForEach",
                            "ProbeJvmHttpRoundtrip",
                            "ProbeJvmHttpAsyncWait",
                        ),
                        env=java_env,
                    )
                except RuntimeError as exc:
                    jvm_compile_error = str(exc)

            if jvm_compile_error is not None or classes_dir is None:
                for spec in selected:
                    if spec.suite == "jvm":
                        results_by_id[spec.probe_id] = ProbeResult(
                            probe_id=spec.probe_id,
                            suite="jvm",
                            passed=False,
                            duration_s=0.0,
                            details={},
                            error=jvm_compile_error or "JVM probe compilation failed",
                        )
            else:
                jvm_runners: dict[str, Callable[[], ProbeResult]] = {
                    "jvm_chm_compute_if_absent": lambda: _run_simple_passing_jvm_probe(
                        probe_id="jvm_chm_compute_if_absent",
                        class_name="ProbeJvmChmComputeIfAbsent",
                        seeds=10,
                        rewind_bin=rewind_bin,
                        classes_dir=classes_dir,
                        cwd=jvm_ws,
                        store_root=store_root,
                        jobs=jobs,
                        agent_jar=agent_jar,
                        env=java_env,
                    ),
                    "jvm_synchronized_list_foreach": lambda: _run_simple_passing_jvm_probe(
                        probe_id="jvm_synchronized_list_foreach",
                        class_name="ProbeJvmSynchronizedListForEach",
                        seeds=10,
                        rewind_bin=rewind_bin,
                        classes_dir=classes_dir,
                        cwd=jvm_ws,
                        store_root=store_root,
                        jobs=jobs,
                        agent_jar=agent_jar,
                        env=java_env,
                    ),
                    "jvm_http_server_roundtrip": lambda: _run_simple_passing_jvm_probe(
                        probe_id="jvm_http_server_roundtrip",
                        class_name="ProbeJvmHttpRoundtrip",
                        seeds=10,
                        rewind_bin=rewind_bin,
                        classes_dir=classes_dir,
                        cwd=jvm_ws,
                        store_root=store_root,
                        jobs=jobs,
                        agent_jar=agent_jar,
                        env=java_env,
                    ),
                    "jvm_http_server_async_wait": lambda: _run_jvm_http_server_async_wait(
                        rewind_bin=rewind_bin,
                        classes_dir=classes_dir,
                        cwd=jvm_ws,
                        store_root=store_root,
                        jobs=jobs,
                        agent_jar=agent_jar,
                        env=java_env,
                    ),
                }
                for spec in selected:
                    if spec.suite == "jvm":
                        results_by_id[spec.probe_id] = jvm_runners[spec.probe_id]()

        if needs_harness:
            if javac_error is not None:
                results_by_id["harness_stale_tmp_jar_ignored"] = ProbeResult(
                    probe_id="harness_stale_tmp_jar_ignored",
                    suite="harness",
                    passed=False,
                    duration_s=0.0,
                    details={},
                    error=javac_error,
                )
            else:
                assert javac_bin is not None
                try:
                    results_by_id["harness_stale_tmp_jar_ignored"] = _run_harness_stale_tmp_jar_ignored(
                        rewind_bin=rewind_bin,
                        javac_bin=javac_bin,
                        tmp_root=tmp_dir,
                        jobs=jobs,
                        java_env=java_env,
                    )
                except RuntimeError as exc:
                    results_by_id["harness_stale_tmp_jar_ignored"] = ProbeResult(
                        probe_id="harness_stale_tmp_jar_ignored",
                        suite="harness",
                        passed=False,
                        duration_s=0.0,
                        details={},
                        error=str(exc),
                    )
    finally:
        if keep_temp:
            print(f"[probe_suite] Kept temp workspace at: {tmp_dir}", file=sys.stderr)
        else:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    return [results_by_id[spec.probe_id] for spec in selected]


def build_json_summary(
    results: Sequence[ProbeResult],
    *,
    suite: str,
    jobs: int,
    rewind_bin: str,
) -> dict[str, Any]:
    """Build machine-readable JSON summary dictionary."""
    passed_count = sum(1 for r in results if r.passed)
    failed_count = len(results) - passed_count
    probes_list: list[dict[str, Any]] = []
    for r in results:
        entry: dict[str, Any] = {
            "probe_id": r.probe_id,
            "suite": r.suite,
            "passed": r.passed,
            "duration_s": r.duration_s,
            "details": r.details,
        }
        if r.error is not None:
            entry["error"] = r.error
        probes_list.append(entry)

    return {
        "suite": suite,
        "rewind_bin": rewind_bin,
        "jobs": jobs,
        "total_probes": len(results),
        "passed_probes": passed_count,
        "failed_probes": failed_count,
        "all_passed": failed_count == 0,
        "probes": probes_list,
    }


def format_markdown_report(results: Sequence[ProbeResult], *, suite: str) -> str:
    """Format probe suite results as a Markdown summary table with failure diagnostics."""
    headers = ("Probe", "Suite", "Status", "Duration (s)", "Details")
    lines = [
        f"Rewind Probe Suite ({suite}): {sum(1 for r in results if r.passed)}/{len(results)} passed",
        "",
        "| " + " | ".join(headers) + " |",
        "| " + " | ".join("---" for _ in headers) + " |",
    ]
    failures: list[ProbeResult] = []
    for r in results:
        status = "PASS" if r.passed else "FAIL"
        compact_details = ", ".join(f"{k}={v}" for k, v in r.details.items()) or "-"
        compact_details = compact_details.replace("|", "\\|")
        lines.append(
            f"| {r.probe_id} | {r.suite} | {status} | {r.duration_s:.3f} | {compact_details} |"
        )
        if not r.passed:
            failures.append(r)

    if failures:
        lines.extend(["", "## Failures"])
        for f in failures:
            lines.append(f"- **{f.probe_id}**: {f.error or 'unknown failure'}")
    return "\n".join(lines)


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    """Parse CLI arguments for the Rewind probe suite."""
    parser = argparse.ArgumentParser(
        description="Run Rewind's automated 10-probe Python/JVM/harness regression suite."
    )
    parser.add_argument(
        "--suite",
        choices=("all", "python", "jvm"),
        default="all",
        help="Probe subset to execute (default: all).",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON summary to stdout.",
    )
    parser.add_argument(
        "--rewind-bin",
        default=None,
        help="Path to the rewind CLI binary (auto-resolved if omitted).",
    )
    parser.add_argument(
        "--agent-jar",
        default=None,
        help="Optional agent JAR path passed to JVM probes 6-9 only (never probe 10).",
    )
    parser.add_argument(
        "--python",
        default=None,
        help="Optional Python executable path passed to Python probes.",
    )
    parser.add_argument(
        "--venv",
        default=None,
        help="Optional virtualenv path passed to Python probes.",
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=2,
        help="Parallel worker jobs passed to rewind check (default: 2, must be >= 1).",
    )
    parser.add_argument(
        "--keep-temp",
        action="store_true",
        help="Preserve the temporary workspace directory for debugging.",
    )
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    """CLI entrypoint for the Rewind probe regression suite."""
    args = parse_args(argv)
    if args.jobs < 1:
        raise SystemExit("--jobs must be >= 1")

    repo_root = default_repo_root()
    rewind_bin = find_rewind_binary(args.rewind_bin, repo_root=repo_root)
    agent_jar = Path(args.agent_jar).expanduser().resolve() if args.agent_jar else None

    results = run_probe_suite(
        suite=args.suite,
        rewind_bin=rewind_bin,
        jobs=args.jobs,
        agent_jar=agent_jar,
        python_arg=args.python,
        venv_arg=args.venv,
        keep_temp=args.keep_temp,
        repo_root=repo_root,
    )

    if args.json:
        summary = build_json_summary(
            results,
            suite=args.suite,
            jobs=args.jobs,
            rewind_bin=str(rewind_bin),
        )
        print(json.dumps(summary, indent=2))
    else:
        print(format_markdown_report(results, suite=args.suite))

    return 0 if all(r.passed for r in results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
