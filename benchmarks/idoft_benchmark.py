#!/usr/bin/env python3
"""External public-corpus / IDoFT-style benchmark runner for Rewind.

Materializes realistic Python and JVM flaky-test pairs modeled after IDoFT,
Luo et al., and Gruber et al. across six flakiness categories, alongside clean
real-world integration patterns, and compares native reruns against Rewind.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
from datetime import datetime, timezone
import importlib.util
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tempfile
import textwrap
import time
from typing import Any, Dict, Iterable, List, Optional, Sequence, Tuple


CATEGORIES: Tuple[str, ...] = (
    "async_wait",
    "concurrency_race",
    "test_order_dependency",
    "collection_order",
    "spurious_wakeup",
    "clock_skew",
)


@dataclass(frozen=True)
class PairCase:
    """Definition of a single buggy/fixed flaky-test benchmark pair."""

    case_id: str
    lang: str  # "python" | "jvm"
    category: str
    corpus_ref: str
    description: str
    mode: str  # "check" | "triage"
    extra_cli_args: Tuple[str, ...]
    imports: Tuple[str, ...]
    buggy_source: str
    fixed_source: str
    buggy_class_name: Optional[str] = None
    fixed_class_name: Optional[str] = None


@dataclass(frozen=True)
class CleanCase:
    """Definition of a clean real-world integration benchmark case."""

    case_id: str
    lang: str  # "python" | "jvm"
    corpus_ref: str
    description: str
    extra_cli_args: Tuple[str, ...]
    imports: Tuple[str, ...]
    source: str
    class_name: Optional[str] = None


@dataclass(frozen=True)
class NativeOutcome:
    """Aggregated results from uninstrumented native trial reruns."""

    runs: int
    failed: int
    repro_rate_pct: float
    runs_to_first_fail: Optional[int]
    ttff_s: Optional[float]
    error: Optional[str] = None


@dataclass(frozen=True)
class RewindOutcome:
    """Parsed metrics from a Rewind ``check --json`` or ``triage --json`` run."""

    mode: str
    passed: int
    failed: int
    total_schedules: int
    distinct_schedules: Optional[int]
    seeds_to_first_fail: Optional[int]
    repro_rate_pct: float
    ttff_s: Optional[float]
    duration_s: float
    replayable: bool
    harness_errors: int
    unmanaged_threads_observed: int
    detected: bool
    exit_code: int
    triage_category: Optional[str] = None
    order_dependent: Optional[bool] = None
    error: Optional[str] = None


@dataclass(frozen=True)
class PairResult:
    """Combined native + Rewind results for a buggy/fixed benchmark pair."""

    case_id: str
    lang: str
    category: str
    corpus_ref: str
    description: str
    mode: str
    buggy_native: NativeOutcome
    buggy_rewind: RewindOutcome
    fixed_native: NativeOutcome
    fixed_rewind: RewindOutcome


@dataclass(frozen=True)
class CleanResult:
    """Combined native + Rewind results for a clean integration case."""

    case_id: str
    lang: str
    corpus_ref: str
    description: str
    native: NativeOutcome
    rewind: RewindOutcome


PAIR_CASES: Tuple[PairCase, ...] = (
    # ------------------------------------------------------------------
    # Category 1: async_wait
    # ------------------------------------------------------------------
    PairCase(
        case_id="py_http_async_wait",
        lang="python",
        category="async_wait",
        corpus_ref="IDoFT / http.server async handler completion",
        description="HTTP handler returns 202 and writes audit asynchronously vs Event/join wait",
        mode="check",
        extra_cli_args=("--step-cost-ns", "1000000"),
        imports=("from http import HTTPStatus", "import threading", "import time"),
        buggy_source=textwrap.dedent(
            """\
            def test_buggy() -> None:
                audit_log: list[str] = []

                def persist_async(request_id: str) -> None:
                    acc = 0
                    for idx in range(20):
                        acc += idx
                    audit_log.append(f"{request_id}:{acc}")

                def handle_post() -> tuple[int, threading.Thread]:
                    worker = threading.Thread(target=persist_async, args=("req-1",))
                    worker.start()
                    return int(HTTPStatus.ACCEPTED), worker

                status, worker = handle_post()
                assert status == 202
                time.sleep(0.002)
                try:
                    assert audit_log == ["req-1:190"], f"Async handler incomplete: {audit_log}"
                finally:
                    worker.join()
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            def test_fixed() -> None:
                audit_log: list[str] = []
                done = threading.Event()

                def persist_async(request_id: str) -> None:
                    try:
                        acc = 0
                        for idx in range(20):
                            acc += idx
                        audit_log.append(f"{request_id}:{acc}")
                    finally:
                        done.set()

                def handle_post() -> tuple[int, threading.Thread]:
                    worker = threading.Thread(target=persist_async, args=("req-1",))
                    worker.start()
                    return int(HTTPStatus.ACCEPTED), worker

                status, worker = handle_post()
                assert status == 202
                assert done.wait(timeout=5.0)
                worker.join()
                assert audit_log == ["req-1:190"]
            """
        ),
    ),
    PairCase(
        case_id="py_watchdog_delayed_queue",
        lang="python",
        category="async_wait",
        corpus_ref="IDoFT / watchdog DelayedQueue callback timing",
        description="Delayed observer callback drained via sleep(5ms) vs blocking Queue.get",
        mode="check",
        extra_cli_args=("--step-cost-ns", "1000000"),
        imports=("import queue", "import threading", "import time"),
        buggy_source=textwrap.dedent(
            """\
            def test_buggy() -> None:
                events: queue.Queue[str] = queue.Queue()
                state = {"processed": 0}

                def emit_event() -> None:
                    for _ in range(20):
                        state["processed"] += 1
                    events.put(f"created:{state['processed']}")

                t = threading.Thread(target=emit_event)
                t.start()
                time.sleep(0.005)
                try:
                    item = events.get_nowait()
                    assert item == "created:20"
                except queue.Empty as exc:
                    raise AssertionError("DelayedQueue event missed 5ms sleep deadline") from exc
                finally:
                    t.join()
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            def test_fixed() -> None:
                events: queue.Queue[str] = queue.Queue()
                state = {"processed": 0}

                def emit_event() -> None:
                    for _ in range(20):
                        state["processed"] += 1
                    events.put(f"created:{state['processed']}")

                t = threading.Thread(target=emit_event)
                t.start()
                try:
                    item = events.get(timeout=5.0)
                    assert item == "created:20"
                finally:
                    t.join()
            """
        ),
    ),
    PairCase(
        case_id="jvm_http_async_wait",
        lang="jvm",
        category="async_wait",
        corpus_ref="IDoFT / JDK HttpServer handler background thread",
        description="HttpServer handler spawns background flush vs CountDownLatch await",
        mode="check",
        extra_cli_args=("--step-cost-ns", "1000000"),
        imports=(),
        buggy_class_name="JvmHttpAsyncWaitBuggy",
        fixed_class_name="JvmHttpAsyncWaitFixed",
        buggy_source=textwrap.dedent(
            """\
            import java.util.concurrent.atomic.AtomicBoolean;

            public class JvmHttpAsyncWaitBuggy {
                public static void main(String[] args) throws Exception {
                    AtomicBoolean flushed = new AtomicBoolean(false);
                    Thread worker = new Thread(() -> {
                        int acc = 0;
                        for (int i = 0; i < 25; i++) {
                            acc += i;
                        }
                        if (acc == 300) {
                            flushed.set(true);
                        }
                    });
                    worker.start();
                    Thread.sleep(2);
                    boolean ok = flushed.get();
                    worker.join();
                    if (!ok) {
                        throw new AssertionError("Async HTTP handler flush missed 2ms sleep window");
                    }
                }
            }
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            import java.util.concurrent.CountDownLatch;
            import java.util.concurrent.TimeUnit;
            import java.util.concurrent.atomic.AtomicBoolean;

            public class JvmHttpAsyncWaitFixed {
                public static void main(String[] args) throws Exception {
                    AtomicBoolean flushed = new AtomicBoolean(false);
                    CountDownLatch done = new CountDownLatch(1);
                    Thread worker = new Thread(() -> {
                        try {
                            int acc = 0;
                            for (int i = 0; i < 25; i++) {
                                acc += i;
                            }
                            if (acc == 300) {
                                flushed.set(true);
                            }
                        } finally {
                            done.countDown();
                        }
                    });
                    worker.start();
                    if (!done.await(5, TimeUnit.SECONDS)) {
                        throw new AssertionError("Timed out waiting for async flush");
                    }
                    worker.join();
                    if (!flushed.get()) {
                        throw new AssertionError("Expected flushed flag to be true");
                    }
                }
            }
            """
        ),
    ),
    PairCase(
        case_id="jvm_future_timeout_margin",
        lang="jvm",
        category="async_wait",
        corpus_ref="Luo et al. / async worker completion poll margin",
        description="Background task polled after fixed Thread.sleep(3) vs CompletableFuture.get",
        mode="check",
        extra_cli_args=("--step-cost-ns", "1000000"),
        imports=(),
        buggy_class_name="JvmFutureMarginBuggy",
        fixed_class_name="JvmFutureMarginFixed",
        buggy_source=textwrap.dedent(
            """\
            import java.util.concurrent.atomic.AtomicReference;

            public class JvmFutureMarginBuggy {
                static int workCount = 0;

                public static void main(String[] args) throws Exception {
                    AtomicReference<String> result = new AtomicReference<>(null);
                    Thread worker = new Thread(() -> {
                        for (int i = 1; i <= 35; i++) {
                            workCount += i;
                        }
                        result.set("done:" + workCount);
                    });
                    worker.start();
                    Thread.sleep(20);
                    String observed = result.get();
                    worker.join();
                    if (!"done:630".equals(observed)) {
                        throw new AssertionError("Future missed 20ms sleep margin: " + observed);
                    }
                }
            }
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            import java.util.concurrent.CompletableFuture;
            import java.util.concurrent.TimeUnit;

            public class JvmFutureMarginFixed {
                static int workCount = 0;

                public static void main(String[] args) throws Exception {
                    CompletableFuture<String> future = new CompletableFuture<>();
                    Thread worker = new Thread(() -> {
                        for (int i = 1; i <= 35; i++) {
                            workCount += i;
                        }
                        future.complete("done:" + workCount);
                    });
                    worker.start();
                    String observed = future.get(5, TimeUnit.SECONDS);
                    worker.join();
                    if (!"done:630".equals(observed)) {
                        throw new AssertionError("Unexpected result: " + observed);
                    }
                }
            }
            """
        ),
    ),
    # ------------------------------------------------------------------
    # Category 2: concurrency_race
    # ------------------------------------------------------------------
    PairCase(
        case_id="py_kombu_pool_toctou",
        lang="python",
        category="concurrency_race",
        corpus_ref="IDoFT / kombu resource pool check-then-act",
        description="Resource pool capacity check-then-acquire TOCTOU vs Lock-guarded pool",
        mode="check",
        extra_cli_args=(),
        imports=("import threading",),
        buggy_source=textwrap.dedent(
            """\
            def test_buggy() -> None:
                max_conns = 1
                in_use: list[int] = []
                peak = 0

                def acquire_and_release(worker_id: int) -> None:
                    nonlocal peak
                    for _ in range(6):
                        if len(in_use) < max_conns:
                            in_use.append(worker_id)
                            if len(in_use) > peak:
                                peak = len(in_use)
                            in_use.pop()

                t1 = threading.Thread(target=acquire_and_release, args=(1,))
                t2 = threading.Thread(target=acquire_and_release, args=(2,))
                t1.start()
                t2.start()
                t1.join()
                t2.join()

                assert peak <= max_conns, f"Pool capacity exceeded (TOCTOU): peak={peak}"
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            def test_fixed() -> None:
                max_conns = 1
                in_use: list[int] = []
                peak = 0
                lock = threading.Lock()

                def acquire_and_release(worker_id: int) -> None:
                    nonlocal peak
                    for _ in range(6):
                        with lock:
                            if len(in_use) < max_conns:
                                in_use.append(worker_id)
                                if len(in_use) > peak:
                                    peak = len(in_use)
                                in_use.pop()

                t1 = threading.Thread(target=acquire_and_release, args=(1,))
                t2 = threading.Thread(target=acquire_and_release, args=(2,))
                t1.start()
                t2.start()
                t1.join()
                t2.join()

                assert peak <= max_conns
            """
        ),
    ),
    PairCase(
        case_id="py_stale_read_publish",
        lang="python",
        category="concurrency_race",
        corpus_ref="Luo et al. / unsynchronized multi-field publication",
        description="Torn multi-field state observed under --stale-reads vs Lock-protected snapshot",
        mode="check",
        extra_cli_args=("--stale-reads",),
        imports=("import threading",),
        buggy_source=textwrap.dedent(
            """\
            def test_buggy() -> None:
                record = {"seq": 0, "checksum": 0}
                torn = False

                def publisher() -> None:
                    for i in range(1, 16):
                        record["seq"] = i
                        record["checksum"] = i * 7

                def observer() -> None:
                    nonlocal torn
                    for _ in range(16):
                        seq = record["seq"]
                        chk = record["checksum"]
                        if seq * 7 != chk:
                            torn = True
                            break

                w = threading.Thread(target=publisher)
                r = threading.Thread(target=observer)
                w.start()
                r.start()
                w.join()
                r.join()

                assert not torn, "Observer saw torn/stale multi-field state"
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            def test_fixed() -> None:
                record = {"seq": 0, "checksum": 0}
                lock = threading.Lock()
                torn = False

                def publisher() -> None:
                    for i in range(1, 16):
                        with lock:
                            record["seq"] = i
                            record["checksum"] = i * 7

                def observer() -> None:
                    nonlocal torn
                    for _ in range(16):
                        with lock:
                            seq = record["seq"]
                            chk = record["checksum"]
                        if seq * 7 != chk:
                            torn = True
                            break

                w = threading.Thread(target=publisher)
                r = threading.Thread(target=observer)
                w.start()
                r.start()
                w.join()
                r.join()

                assert not torn
            """
        ),
    ),
    PairCase(
        case_id="jvm_disruptor_capacity_race",
        lang="jvm",
        category="concurrency_race",
        corpus_ref="LMAX Disruptor / ring-buffer capacity check-then-act",
        description="Unsynchronized slot reservation check-then-act vs synchronized/AtomicInteger",
        mode="check",
        extra_cli_args=(),
        imports=(),
        buggy_class_name="JvmDisruptorRaceBuggy",
        fixed_class_name="JvmDisruptorRaceFixed",
        buggy_source=textwrap.dedent(
            """\
            public class JvmDisruptorRaceBuggy {
                static int reserved = 0;
                static int peak = 0;
                static final int CAPACITY = 1;

                public static void main(String[] args) throws Exception {
                    Runnable producer = () -> {
                        for (int i = 0; i < 10; i++) {
                            if (reserved < CAPACITY) {
                                reserved++;
                                if (reserved > peak) {
                                    peak = reserved;
                                }
                                reserved--;
                            }
                        }
                    };
                    Thread p1 = new Thread(producer);
                    Thread p2 = new Thread(producer);
                    p1.start();
                    p2.start();
                    p1.join();
                    p2.join();
                    if (peak > CAPACITY) {
                        throw new AssertionError("Ring buffer capacity exceeded: peak=" + peak);
                    }
                }
            }
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            import java.util.concurrent.atomic.AtomicInteger;

            public class JvmDisruptorRaceFixed {
                static final int CAPACITY = 1;

                public static void main(String[] args) throws Exception {
                    AtomicInteger reserved = new AtomicInteger(0);
                    AtomicInteger peak = new AtomicInteger(0);
                    Runnable producer = () -> {
                        for (int i = 0; i < 10; i++) {
                            int prev = reserved.getAndUpdate(v -> v < CAPACITY ? v + 1 : v);
                            if (prev < CAPACITY) {
                                int cur = prev + 1;
                                peak.accumulateAndGet(cur, Math::max);
                                reserved.decrementAndGet();
                            }
                        }
                    };
                    Thread p1 = new Thread(producer);
                    Thread p2 = new Thread(producer);
                    p1.start();
                    p2.start();
                    p1.join();
                    p2.join();
                    if (peak.get() > CAPACITY) {
                        throw new AssertionError("Ring buffer capacity exceeded: peak=" + peak.get());
                    }
                }
            }
            """
        ),
    ),
    PairCase(
        case_id="jvm_concurrent_map_cta",
        lang="jvm",
        category="concurrency_race",
        corpus_ref="IDoFT / ConcurrentHashMap check-then-act",
        description="Non-atomic if (!map.containsKey) map.put vs ConcurrentHashMap.computeIfAbsent",
        mode="check",
        extra_cli_args=(),
        imports=(),
        buggy_class_name="JvmConcurrentMapCtaBuggy",
        fixed_class_name="JvmConcurrentMapCtaFixed",
        buggy_source=textwrap.dedent(
            """\
            import java.util.concurrent.ConcurrentHashMap;
            import java.util.concurrent.atomic.AtomicInteger;

            public class JvmConcurrentMapCtaBuggy {
                public static void main(String[] args) throws Exception {
                    ConcurrentHashMap<String, String> cache = new ConcurrentHashMap<>();
                    AtomicInteger builds = new AtomicInteger(0);
                    Runnable task = () -> {
                        for (int i = 0; i < 4; i++) {
                            String key = "k" + i;
                            if (!cache.containsKey(key)) {
                                builds.incrementAndGet();
                                cache.put(key, "val-" + key);
                            }
                        }
                    };
                    Thread t1 = new Thread(task);
                    Thread t2 = new Thread(task);
                    t1.start();
                    t2.start();
                    t1.join();
                    t2.join();
                    if (builds.get() != 4) {
                        throw new AssertionError("Duplicate TOCTOU initializations: builds=" + builds.get());
                    }
                }
            }
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            import java.util.concurrent.ConcurrentHashMap;
            import java.util.concurrent.atomic.AtomicInteger;

            public class JvmConcurrentMapCtaFixed {
                public static void main(String[] args) throws Exception {
                    ConcurrentHashMap<String, String> cache = new ConcurrentHashMap<>();
                    AtomicInteger builds = new AtomicInteger(0);
                    Runnable task = () -> {
                        for (int i = 0; i < 4; i++) {
                            String key = "k" + i;
                            cache.computeIfAbsent(key, k -> {
                                builds.incrementAndGet();
                                return "val-" + k;
                            });
                        }
                    };
                    Thread t1 = new Thread(task);
                    Thread t2 = new Thread(task);
                    t1.start();
                    t2.start();
                    t1.join();
                    t2.join();
                    if (builds.get() != 4) {
                        throw new AssertionError("Expected 4 initializations, got " + builds.get());
                    }
                }
            }
            """
        ),
    ),
    # ------------------------------------------------------------------
    # Category 3: test_order_dependency
    # ------------------------------------------------------------------
    PairCase(
        case_id="py_test_order_global_leak",
        lang="python",
        category="test_order_dependency",
        corpus_ref="IDoFT / Gruber et al. OD shared module cache leak",
        description="Shared module _CACHE mutated without cleanup vs try/finally restore (triage)",
        mode="triage",
        extra_cli_args=(),
        imports=("import threading",),
        buggy_source=textwrap.dedent(
            """\
            _CACHE: dict[str, str] = {"mode": "default"}


            def test_victim() -> None:
                lock = threading.Lock()
                observed: list[str] = []

                def reader() -> None:
                    with lock:
                        observed.append(_CACHE["mode"])

                th = threading.Thread(target=reader)
                th.start()
                th.join()
                assert observed == ["default"], f"Order-dependent cache leak: {observed}"


            def test_polluter() -> None:
                _CACHE["mode"] = "polluted"
                assert _CACHE["mode"] == "polluted"
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            _CACHE: dict[str, str] = {"mode": "default"}


            def test_victim() -> None:
                lock = threading.Lock()
                observed: list[str] = []

                def reader() -> None:
                    with lock:
                        observed.append(_CACHE["mode"])

                th = threading.Thread(target=reader)
                th.start()
                th.join()
                assert observed == ["default"]


            def test_polluter() -> None:
                prev = _CACHE["mode"]
                try:
                    _CACHE["mode"] = "polluted"
                    assert _CACHE["mode"] == "polluted"
                finally:
                    _CACHE["mode"] = prev
            """
        ),
    ),
    PairCase(
        case_id="jvm_test_order_static_leak",
        lang="jvm",
        category="test_order_dependency",
        corpus_ref="IDoFT / JUnit static field pollution across test methods",
        description="Static MODE mutated by polluter without cleanup vs finally restore (triage)",
        mode="triage",
        extra_cli_args=(),
        imports=(),
        buggy_class_name="JvmOrderLeakBuggyTest",
        fixed_class_name="JvmOrderLeakFixedTest",
        buggy_source=textwrap.dedent(
            """\
            import org.junit.jupiter.api.Test;

            public class JvmOrderLeakBuggyTest {
                static String MODE = "default";

                @Test
                public void aVictimTest() throws Exception {
                    final String[] observed = new String[1];
                    Thread th = new Thread(() -> observed[0] = MODE);
                    th.start();
                    th.join();
                    if (!"default".equals(observed[0])) {
                        throw new AssertionError("Order-dependent static MODE leak: " + observed[0]);
                    }
                }

                @Test
                public void bPolluterTest() {
                    MODE = "polluted";
                    if (!"polluted".equals(MODE)) {
                        throw new AssertionError("Expected polluted mode");
                    }
                }
            }
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            import org.junit.jupiter.api.Test;

            public class JvmOrderLeakFixedTest {
                static String MODE = "default";

                @Test
                public void aVictimTest() throws Exception {
                    final String[] observed = new String[1];
                    Thread th = new Thread(() -> observed[0] = MODE);
                    th.start();
                    th.join();
                    if (!"default".equals(observed[0])) {
                        throw new AssertionError("Unexpected MODE: " + observed[0]);
                    }
                }

                @Test
                public void bPolluterTest() {
                    String prev = MODE;
                    try {
                        MODE = "polluted";
                        if (!"polluted".equals(MODE)) {
                            throw new AssertionError("Expected polluted mode");
                        }
                    } finally {
                        MODE = prev;
                    }
                }
            }
            """
        ),
    ),
    # ------------------------------------------------------------------
    # Category 4: collection_order
    # ------------------------------------------------------------------
    PairCase(
        case_id="py_collection_order_set",
        lang="python",
        category="collection_order",
        corpus_ref="IDoFT / unordered Python set serialization assumption",
        description="Assumes list(set) order matches literal vs sorted(set)",
        mode="check",
        extra_cli_args=("--collection-shuffle",),
        imports=("import json",),
        buggy_source=textwrap.dedent(
            """\
            def test_buggy() -> None:
                expected = ["alpha", "beta", "delta", "epsilon", "gamma"]
                tags = set(expected)
                serialized = json.dumps(list(tags))
                assert serialized == json.dumps(expected), f"Set iteration order drifted: {serialized}"
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            def test_fixed() -> None:
                expected = ["alpha", "beta", "delta", "epsilon", "gamma"]
                tags = set(expected)
                serialized = json.dumps(sorted(tags))
                assert serialized == json.dumps(expected)
            """
        ),
    ),
    PairCase(
        case_id="jvm_hashset_iteration_order",
        lang="jvm",
        category="collection_order",
        corpus_ref="IDoFT / HashSet iteration order assumption",
        description="Joins HashSet<String> assuming insertion order vs TreeSet<String>",
        mode="check",
        extra_cli_args=("--collection-shuffle",),
        imports=(),
        buggy_class_name="JvmHashSetOrderBuggy",
        fixed_class_name="JvmHashSetOrderFixed",
        buggy_source=textwrap.dedent(
            """\
            import java.util.Arrays;
            import java.util.HashSet;
            import java.util.Set;

            public class JvmHashSetOrderBuggy {
                public static void main(String[] args) {
                    Set<String> items = new HashSet<>(Arrays.asList("alpha", "beta", "delta", "gamma"));
                    String joined = String.join(",", items);
                    if (!"alpha,beta,delta,gamma".equals(joined)) {
                        throw new AssertionError("HashSet iteration order drifted: " + joined);
                    }
                }
            }
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            import java.util.Arrays;
            import java.util.Set;
            import java.util.TreeSet;

            public class JvmHashSetOrderFixed {
                public static void main(String[] args) {
                    Set<String> items = new TreeSet<>(Arrays.asList("alpha", "beta", "delta", "gamma"));
                    String joined = String.join(",", items);
                    if (!"alpha,beta,delta,gamma".equals(joined)) {
                        throw new AssertionError("Unexpected TreeSet order: " + joined);
                    }
                }
            }
            """
        ),
    ),
    # ------------------------------------------------------------------
    # Category 5: spurious_wakeup
    # ------------------------------------------------------------------
    PairCase(
        case_id="py_condition_spurious_wakeup",
        lang="python",
        category="spurious_wakeup",
        corpus_ref="Luo et al. / Condition.wait guarded by if instead of while",
        description="if not ready: cond.wait() vs while not ready: cond.wait()",
        mode="check",
        extra_cli_args=("--spurious-wakeups",),
        imports=("import threading",),
        buggy_source=textwrap.dedent(
            """\
            def test_buggy() -> None:
                cond = threading.Condition()
                ready = False

                def producer() -> None:
                    nonlocal ready
                    for _ in range(5):
                        pass
                    with cond:
                        ready = True
                        cond.notify_all()

                t = threading.Thread(target=producer)
                t.start()
                with cond:
                    if not ready:
                        cond.wait()
                    assert ready, "Spurious wakeup bypassed if-guarded Condition.wait()"
                t.join()
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            def test_fixed() -> None:
                cond = threading.Condition()
                ready = False

                def producer() -> None:
                    nonlocal ready
                    for _ in range(5):
                        pass
                    with cond:
                        ready = True
                        cond.notify_all()

                t = threading.Thread(target=producer)
                t.start()
                with cond:
                    while not ready:
                        cond.wait()
                    assert ready
                t.join()
            """
        ),
    ),
    PairCase(
        case_id="jvm_okio_spurious_wakeup",
        lang="jvm",
        category="spurious_wakeup",
        corpus_ref="okio / Object.wait guarded by if (!ready)",
        description="Monitor Object.wait() inside if (!ready) vs while (!ready)",
        mode="check",
        extra_cli_args=("--spurious-wakeups",),
        imports=(),
        buggy_class_name="JvmOkioSpuriousBuggy",
        fixed_class_name="JvmOkioSpuriousFixed",
        buggy_source=textwrap.dedent(
            """\
            public class JvmOkioSpuriousBuggy {
                static final Object MONITOR = new Object();
                static boolean ready = false;

                public static void main(String[] args) throws Exception {
                    Thread notifier = new Thread(() -> {
                        int spin = 0;
                        for (int i = 0; i < 6; i++) {
                            spin += i;
                        }
                        synchronized (MONITOR) {
                            if (spin >= 0) {
                                ready = true;
                                MONITOR.notifyAll();
                            }
                        }
                    });
                    notifier.start();
                    synchronized (MONITOR) {
                        if (!ready) {
                            MONITOR.wait();
                        }
                        if (!ready) {
                            throw new AssertionError("Spurious wakeup bypassed if(!ready) wait");
                        }
                    }
                    notifier.join();
                }
            }
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            public class JvmOkioSpuriousFixed {
                static final Object MONITOR = new Object();
                static boolean ready = false;

                public static void main(String[] args) throws Exception {
                    Thread notifier = new Thread(() -> {
                        int spin = 0;
                        for (int i = 0; i < 6; i++) {
                            spin += i;
                        }
                        synchronized (MONITOR) {
                            if (spin >= 0) {
                                ready = true;
                                MONITOR.notifyAll();
                            }
                        }
                    });
                    notifier.start();
                    synchronized (MONITOR) {
                        while (!ready) {
                            MONITOR.wait();
                        }
                        if (!ready) {
                            throw new AssertionError("Expected ready == true");
                        }
                    }
                    notifier.join();
                }
            }
            """
        ),
    ),
    # ------------------------------------------------------------------
    # Category 6: clock_skew
    # ------------------------------------------------------------------
    PairCase(
        case_id="py_clock_skew_expiry",
        lang="python",
        category="clock_skew",
        corpus_ref="Gruber et al. / wall-clock time.time() TTL skew",
        description="Cache TTL checked via time.time() under --clock-chaos vs time.monotonic()",
        mode="check",
        extra_cli_args=("--clock-chaos",),
        imports=("import threading", "import time"),
        buggy_source=textwrap.dedent(
            """\
            def test_buggy() -> None:
                issued_at = time.time()
                ttl_s = 1.0
                result: list[float] = []

                def check_ttl() -> None:
                    result.append(time.time() - issued_at)

                t = threading.Thread(target=check_ttl)
                t.start()
                t.join()
                elapsed = result[0]
                assert 0.0 <= elapsed < ttl_s, f"Wall-clock skew broke TTL check: elapsed={elapsed}"
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            def test_fixed() -> None:
                issued_at = time.monotonic()
                ttl_s = 1.0
                result: list[float] = []

                def check_ttl() -> None:
                    result.append(time.monotonic() - issued_at)

                t = threading.Thread(target=check_ttl)
                t.start()
                t.join()
                elapsed = result[0]
                assert 0.0 <= elapsed < ttl_s
            """
        ),
    ),
    PairCase(
        case_id="jvm_clock_skew_expiry",
        lang="jvm",
        category="clock_skew",
        corpus_ref="Gruber et al. / System.currentTimeMillis() wall-clock skew",
        description="Elapsed TTL via currentTimeMillis() under --clock-chaos vs nanoTime()",
        mode="check",
        extra_cli_args=("--clock-chaos",),
        imports=(),
        buggy_class_name="JvmClockSkewBuggy",
        fixed_class_name="JvmClockSkewFixed",
        buggy_source=textwrap.dedent(
            """\
            public class JvmClockSkewBuggy {
                public static void main(String[] args) throws Exception {
                    long startMs = System.currentTimeMillis();
                    final long[] elapsedMs = new long[1];
                    Thread t = new Thread(() -> elapsedMs[0] = System.currentTimeMillis() - startMs);
                    t.start();
                    t.join();
                    if (elapsedMs[0] < 0L || elapsedMs[0] >= 1000L) {
                        throw new AssertionError("Wall-clock skew broke TTL check: elapsedMs=" + elapsedMs[0]);
                    }
                }
            }
            """
        ),
        fixed_source=textwrap.dedent(
            """\
            public class JvmClockSkewFixed {
                public static void main(String[] args) throws Exception {
                    long startNs = System.nanoTime();
                    final long[] elapsedNs = new long[1];
                    Thread t = new Thread(() -> elapsedNs[0] = System.nanoTime() - startNs);
                    t.start();
                    t.join();
                    if (elapsedNs[0] < 0L || elapsedNs[0] >= 1_000_000_000L) {
                        throw new AssertionError("Unexpected monotonic elapsedNs=" + elapsedNs[0]);
                    }
                }
            }
            """
        ),
    ),
)


CLEAN_CASES: Tuple[CleanCase, ...] = (
    CleanCase(
        case_id="py_clean_http_server",
        lang="python",
        corpus_ref="stdlib http.server.HTTPServer",
        description="Loopback HTTPServer GET round trip with clean shutdown",
        extra_cli_args=(),
        imports=(
            "import http.client",
            "from http.server import BaseHTTPRequestHandler, HTTPServer",
            "import threading",
        ),
        source=textwrap.dedent(
            """\
            def test_clean() -> None:
                class Handler(BaseHTTPRequestHandler):
                    def do_GET(self) -> None:
                        self.send_response(200)
                        self.send_header("Content-Length", "2")
                        self.end_headers()
                        self.wfile.write(b"ok")

                    def log_message(self, format: str, *args: object) -> None:
                        return

                srv = HTTPServer(("127.0.0.1", 0), Handler)
                port = srv.server_address[1]
                th = threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.05})
                th.start()
                try:
                    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    try:
                        conn.request("GET", "/")
                        resp = conn.getresponse()
                        body = resp.read()
                        assert resp.status == 200 and body == b"ok"
                    finally:
                        conn.close()
                finally:
                    srv.shutdown()
                    th.join(timeout=5)
                    srv.server_close()
            """
        ),
    ),
    CleanCase(
        case_id="py_clean_subprocess_timeout",
        lang="python",
        corpus_ref="stdlib subprocess.run(..., timeout=30)",
        description="Subprocess invocation with explicit timeout=30",
        extra_cli_args=(),
        imports=("import subprocess", "import sys"),
        source=textwrap.dedent(
            """\
            def test_clean() -> None:
                proc = subprocess.run(
                    [sys.executable, "-c", "print('rewind-ok')"],
                    capture_output=True,
                    text=True,
                    timeout=30,
                    check=True,
                )
                assert proc.stdout.strip() == "rewind-ok"
            """
        ),
    ),
    CleanCase(
        case_id="py_clean_multiprocessing_spawn",
        lang="python",
        corpus_ref="stdlib multiprocessing.get_context('spawn').Pool",
        description="Spawn multiprocessing Pool(2) executing top-level worker function",
        extra_cli_args=(),
        imports=("import multiprocessing as mp",),
        source=textwrap.dedent(
            """\
            def _mp_square(value: int) -> int:
                return value * value


            def test_clean() -> None:
                ctx = mp.get_context("spawn")
                with ctx.Pool(2) as pool:
                    results = pool.map(_mp_square, [1, 2, 3, 4])
                assert results == [1, 4, 9, 16]
            """
        ),
    ),
    CleanCase(
        case_id="py_clean_threadpoolexecutor",
        lang="python",
        corpus_ref="stdlib concurrent.futures.ThreadPoolExecutor",
        description="ThreadPoolExecutor map and Future.result synchronization",
        extra_cli_args=(),
        imports=("from concurrent.futures import ThreadPoolExecutor",),
        source=textwrap.dedent(
            """\
            def test_clean() -> None:
                with ThreadPoolExecutor(max_workers=2) as pool:
                    futures = [pool.submit(lambda x: x + 10, i) for i in range(4)]
                    values = [fut.result(timeout=5) for fut in futures]
                assert values == [10, 11, 12, 13]
            """
        ),
    ),
    CleanCase(
        case_id="jvm_clean_chm_compute_if_absent",
        lang="jvm",
        corpus_ref="JDK ConcurrentHashMap.computeIfAbsent",
        description="Multi-step computeIfAbsent lambda across concurrent threads",
        extra_cli_args=(),
        imports=(),
        class_name="JvmCleanChmCompute",
        source=textwrap.dedent(
            """\
            import java.util.concurrent.ConcurrentHashMap;

            public class JvmCleanChmCompute {
                public static void main(String[] args) throws Exception {
                    ConcurrentHashMap<String, Integer> map = new ConcurrentHashMap<>();
                    Runnable worker = () -> {
                        for (int i = 0; i < 4; i++) {
                            String key = "item-" + i;
                            map.computeIfAbsent(key, k -> {
                                int base = k.length() * 10;
                                return base + 7;
                            });
                        }
                    };
                    Thread t1 = new Thread(worker);
                    Thread t2 = new Thread(worker);
                    t1.start();
                    t2.start();
                    t1.join();
                    t2.join();
                    if (map.size() != 4 || !Integer.valueOf(67).equals(map.get("item-0"))) {
                        throw new AssertionError("Unexpected map state: " + map);
                    }
                }
            }
            """
        ),
    ),
    CleanCase(
        case_id="jvm_clean_sync_list_foreach",
        lang="jvm",
        corpus_ref="JDK Collections.synchronizedList(...).forEach",
        description="Concurrent synchronizedList.forEach aggregation across threads",
        extra_cli_args=(),
        imports=(),
        class_name="JvmCleanSyncListForEach",
        source=textwrap.dedent(
            """\
            import java.util.ArrayList;
            import java.util.Arrays;
            import java.util.Collections;
            import java.util.List;
            import java.util.concurrent.atomic.AtomicInteger;

            public class JvmCleanSyncListForEach {
                public static void main(String[] args) throws Exception {
                    List<Integer> list = Collections.synchronizedList(
                            new ArrayList<>(Arrays.asList(1, 2, 3, 4)));
                    AtomicInteger sum = new AtomicInteger(0);
                    Runnable reader = () -> list.forEach(sum::addAndGet);
                    Thread t1 = new Thread(reader);
                    Thread t2 = new Thread(reader);
                    t1.start();
                    t2.start();
                    t1.join();
                    t2.join();
                    if (sum.get() != 20) {
                        throw new AssertionError("Unexpected sum: " + sum.get());
                    }
                }
            }
            """
        ),
    ),
    CleanCase(
        case_id="jvm_clean_http_server",
        lang="jvm",
        corpus_ref="JDK com.sun.net.httpserver.HttpServer",
        description="Loopback HttpServer round trip via HttpURLConnection",
        extra_cli_args=(),
        imports=(),
        class_name="JvmCleanHttpServer",
        source=textwrap.dedent(
            """\
            import com.sun.net.httpserver.HttpServer;
            import java.io.InputStream;
            import java.io.OutputStream;
            import java.net.HttpURLConnection;
            import java.net.InetAddress;
            import java.net.InetSocketAddress;
            import java.net.URL;
            import java.nio.charset.StandardCharsets;

            public class JvmCleanHttpServer {
                public static void main(String[] args) throws Exception {
                    HttpServer server = HttpServer.create(
                            new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 0);
                    server.createContext("/ping", exchange -> {
                        byte[] payload = "pong".getBytes(StandardCharsets.UTF_8);
                        exchange.sendResponseHeaders(200, payload.length);
                        try (OutputStream os = exchange.getResponseBody()) {
                            os.write(payload);
                        }
                    });
                    server.start();
                    try {
                        int port = server.getAddress().getPort();
                        HttpURLConnection conn = (HttpURLConnection)
                                new URL("http://127.0.0.1:" + port + "/ping").openConnection();
                        conn.setConnectTimeout(5000);
                        conn.setReadTimeout(5000);
                        try {
                            int code = conn.getResponseCode();
                            byte[] buf = new byte[16];
                            int n;
                            try (InputStream is = conn.getInputStream()) {
                                n = is.read(buf);
                            }
                            String body = n > 0 ? new String(buf, 0, n, StandardCharsets.UTF_8) : "";
                            if (code != 200 || !"pong".equals(body)) {
                                throw new AssertionError("Bad HTTP response: " + code + " " + body);
                            }
                        } finally {
                            conn.disconnect();
                        }
                    } finally {
                        server.stop(0);
                    }
                }
            }
            """
        ),
    ),
    CleanCase(
        case_id="jvm_clean_varhandle_fence",
        lang="jvm",
        corpus_ref="JDK VarHandle.releaseFence / acquireFence",
        description="Fence-ordered publication under --stale-reads",
        extra_cli_args=("--stale-reads",),
        imports=(),
        class_name="JvmCleanVarHandleFence",
        source=textwrap.dedent(
            """\
            import java.lang.invoke.VarHandle;
            import java.util.concurrent.CountDownLatch;

            public class JvmCleanVarHandleFence {
                static int payload = 0;

                public static void main(String[] args) throws Exception {
                    CountDownLatch published = new CountDownLatch(1);
                    final int[] observed = new int[1];
                    Thread writer = new Thread(() -> {
                        payload = 42;
                        VarHandle.releaseFence();
                        published.countDown();
                    });
                    Thread reader = new Thread(() -> {
                        try {
                            published.await();
                        } catch (InterruptedException e) {
                            Thread.currentThread().interrupt();
                            return;
                        }
                        VarHandle.acquireFence();
                        observed[0] = payload;
                    });
                    writer.start();
                    reader.start();
                    writer.join();
                    reader.join();
                    if (observed[0] != 42) {
                        throw new AssertionError("Stale payload observed despite fence: " + observed[0]);
                    }
                }
            }
            """
        ),
    ),
)


JUNIT_TEST_ANNOTATION_STUB = textwrap.dedent(
    """\
    package org.junit.jupiter.api;

    import java.lang.annotation.Retention;
    import java.lang.annotation.RetentionPolicy;

    @Retention(RetentionPolicy.RUNTIME)
    public @interface Test {}
    """
)

NATIVE_ORDER_RUNNER_JAVA = textwrap.dedent(
    """\
    import java.lang.annotation.Annotation;
    import java.lang.reflect.Method;
    import java.util.ArrayList;
    import java.util.Arrays;
    import java.util.Comparator;
    import java.util.List;

    public class NativeOrderRunner {
        public static void main(String[] args) throws Throwable {
            if (args.length < 1) {
                throw new IllegalArgumentException("Usage: NativeOrderRunner <TestClass>");
            }
            Class<?> clazz = Class.forName(args[0]);
            Method[] methods = clazz.getDeclaredMethods();
            Arrays.sort(methods, Comparator.comparing(Method::getName));
            List<Method> tests = new ArrayList<>();
            for (Method m : methods) {
                for (Annotation ann : m.getAnnotations()) {
                    if ("org.junit.jupiter.api.Test".equals(ann.annotationType().getName())) {
                        tests.add(m);
                        break;
                    }
                }
            }
            if (tests.isEmpty()) {
                throw new IllegalStateException("No @Test methods found on " + args[0]);
            }
            Object instance = clazz.getDeclaredConstructor().newInstance();
            for (Method test : tests) {
                test.setAccessible(true);
                test.invoke(instance);
            }
        }
    }
    """
)


def default_repo_root() -> Path:
    """Resolve repository root dynamically relative to this file."""
    return Path(__file__).resolve().parent.parent


def find_rewind_binary(explicit: Optional[str], repo_root: Optional[Path] = None) -> Path:
    """Locate the ``rewind`` CLI executable."""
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


def find_agent_jar(explicit: Optional[str], repo_root: Optional[Path] = None) -> Optional[Path]:
    """Locate ``rewind-agent-all.jar`` if present (explicit, env, or repo build)."""
    if explicit:
        cand = Path(explicit).expanduser()
        if cand.is_file():
            return cand.resolve()
        raise FileNotFoundError(f"Specified --agent-jar does not exist: {explicit}")

    env_jar = os.environ.get("REWIND_AGENT_JAR", "").strip()
    if env_jar:
        cand = Path(env_jar).expanduser()
        if cand.is_file():
            return cand.resolve()

    root = repo_root or default_repo_root()
    for name in ("rewind-agent-all.jar", "rewind-agent.jar"):
        cand = root / "java" / "rewind-agent" / "build" / "libs" / name
        if cand.is_file():
            return cand.resolve()
    return None


def resolve_python_flags(
    python_arg: Optional[str],
    venv_arg: Optional[str],
    repo_root: Path,
) -> List[str]:
    """Build optional ``--python`` / ``--venv`` flags for ``rewind``."""
    flags: List[str] = []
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


def resolve_native_python(
    python_arg: Optional[str],
    venv_arg: Optional[str],
    repo_root: Path,
) -> Optional[Path]:
    """Locate a Python interpreter capable of running native ``pytest`` trials."""
    candidates: List[Path] = []
    if python_arg:
        candidates.append(Path(python_arg).expanduser())
    if venv_arg:
        vdir = Path(venv_arg).expanduser()
        candidates.extend([vdir / "bin" / "python", vdir / "Scripts" / "python.exe"])
    example_venv = repo_root / "examples" / "py-uv-project" / ".venv"
    candidates.extend([example_venv / "bin" / "python", example_venv / "Scripts" / "python.exe"])
    candidates.append(Path(sys.executable))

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


def _is_working_jdk_home(home: Path) -> bool:
    javac = home / "bin" / "javac"
    java = home / "bin" / "java"
    if not (javac.is_file() and java.is_file()):
        return False
    probe = subprocess.run(
        [str(javac), "-version"],
        capture_output=True,
        text=True,
        check=False,
    )
    return probe.returncode == 0


def find_java_toolchain() -> Tuple[Path, Path, Dict[str, str]]:
    """Locate working ``javac`` and ``java`` executables and build an execution env."""
    env = os.environ.copy()

    def _from_home(home: Path) -> Optional[Tuple[Path, Path, Dict[str, str]]]:
        if _is_working_jdk_home(home):
            env_copy = env.copy()
            env_copy["JAVA_HOME"] = str(home)
            env_copy["PATH"] = f"{home / 'bin'}{os.pathsep}{env_copy.get('PATH', '')}"
            return home / "bin" / "javac", home / "bin" / "java", env_copy
        return None

    env_home = env.get("JAVA_HOME", "").strip()
    if env_home:
        found = _from_home(Path(env_home).expanduser())
        if found is not None:
            return found

    which_javac = shutil.which("javac")
    which_java = shutil.which("java")
    if which_javac and which_java:
        probe = subprocess.run([which_javac, "-version"], capture_output=True, text=True, check=False)
        if probe.returncode == 0:
            return Path(which_javac).resolve(), Path(which_java).resolve(), env

    search_roots = (
        Path.home() / "Library" / "Java" / "JavaVirtualMachines",
        Path("/Library/Java/JavaVirtualMachines"),
        Path.home() / ".gradle" / "jdks",
        Path.home() / ".sdkman" / "candidates" / "java",
        Path("/opt/homebrew/opt"),
        Path("/usr/lib/jvm"),
    )
    candidates: List[Path] = []
    for root in search_roots:
        if not root.is_dir():
            continue
        for javac_path in root.glob("**/bin/javac"):
            if javac_path.is_file():
                candidates.append(javac_path.parent.parent)

    def _rank_jdk(home: Path) -> Tuple[int, str]:
        text = str(home).lower()
        for idx, ver in enumerate(("21", "17", "16", "25", "11")):
            if ver in text:
                return (idx, text)
        return (99, text)

    for jdk_home in sorted(set(candidates), key=_rank_jdk):
        found = _from_home(jdk_home)
        if found is not None:
            return found

    raise FileNotFoundError(
        "Could not locate a working JDK (javac/java). Set JAVA_HOME or install JDK 16+."
    )


def select_cases(
    *,
    lang: str = "all",
    categories_arg: Optional[str] = None,
) -> Tuple[List[PairCase], List[CleanCase]]:
    """Filter pair and clean cases by language and optional comma-separated categories."""
    valid_categories = set(CATEGORIES) | {"clean_integration"}
    selected_cats: Optional[set[str]] = None

    if categories_arg:
        selected_cats = set()
        for raw in categories_arg.split(","):
            name = raw.strip()
            if not name:
                continue
            if name not in valid_categories:
                valid_list = ", ".join((*CATEGORIES, "clean_integration"))
                raise ValueError(f"Unknown category {name!r}; expected one of: {valid_list}")
            selected_cats.add(name)
        if not selected_cats:
            raise ValueError("--categories produced an empty selection")

    pairs = [
        case
        for case in PAIR_CASES
        if (lang == "all" or case.lang == lang)
        and (selected_cats is None or case.category in selected_cats)
    ]
    cleans = [
        case
        for case in CLEAN_CASES
        if (lang == "all" or case.lang == lang)
        and (selected_cats is None or "clean_integration" in selected_cats)
    ]
    return pairs, cleans


def render_python_pair_module(case: PairCase) -> str:
    """Render a Python pytest file for a buggy/fixed benchmark pair."""
    lines = [
        f'"""IDoFT benchmark pair ({case.category}): {case.case_id} — {case.description}."""',
        "",
        "from __future__ import annotations",
        "",
    ]
    if case.imports:
        lines.extend(case.imports)
        lines.extend(["", ""])
    else:
        lines.append("")

    if case.mode == "triage":
        lines.append(case.buggy_source.rstrip())
        lines.append("")
        return "\n".join(lines)

    lines.append(case.buggy_source.rstrip())
    lines.extend(["", ""])
    lines.append(case.fixed_source.rstrip())
    lines.append("")
    return "\n".join(lines)


def render_python_fixed_triage_module(case: PairCase) -> str:
    """Render the standalone fixed Python module for order-dependency triage."""
    lines = [
        f'"""IDoFT fixed order-dependency module: {case.case_id}."""',
        "",
        "from __future__ import annotations",
        "",
    ]
    if case.imports:
        lines.extend(case.imports)
        lines.extend(["", ""])
    else:
        lines.append("")
    lines.append(case.fixed_source.rstrip())
    lines.append("")
    return "\n".join(lines)


def render_python_clean_module(case: CleanCase) -> str:
    """Render a Python pytest file for a clean real-world integration pattern."""
    lines = [
        f'"""Clean integration benchmark: {case.case_id} — {case.description}."""',
        "",
        "from __future__ import annotations",
        "",
    ]
    if case.imports:
        lines.extend(case.imports)
        lines.extend(["", ""])
    else:
        lines.append("")
    lines.append(case.source.rstrip())
    lines.append("")
    return "\n".join(lines)


@dataclass(frozen=True)
class MaterializedWorkspace:
    """Paths inside a materialized temporary benchmark workspace."""

    root: Path
    py_project_dir: Path
    jvm_src_dir: Path
    jvm_classes_dir: Path
    store_root: Path


def materialize_workspace(
    workspace_dir: Path,
    pairs: Sequence[PairCase],
    cleans: Sequence[CleanCase],
    repo_root: Optional[Path] = None,
) -> MaterializedWorkspace:
    """Create temporary Python pytest project and JVM source tree."""
    root = repo_root or default_repo_root()
    py_pkg_dir = root / "python"

    py_project_dir = workspace_dir / "py_suite"
    py_tests_dir = py_project_dir / "tests"
    py_tests_dir.mkdir(parents=True, exist_ok=True)

    pyproject_lines = [
        "[project]",
        'name = "rewind-idoft-benchmark"',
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

    pyproject_lines.extend(
        [
            "[tool.rewindpy]",
            'runner = "pytest"',
            "",
            "[tool.pytest.ini_options]",
            'testpaths = ["tests"]',
            'pythonpath = ["."]',
            'addopts = "--capture=sys"',
            "",
        ]
    )
    (py_project_dir / "pyproject.toml").write_text("\n".join(pyproject_lines), encoding="utf-8")

    for pair in pairs:
        if pair.lang != "python":
            continue
        (py_tests_dir / f"test_{pair.case_id}.py").write_text(
            render_python_pair_module(pair),
            encoding="utf-8",
        )
        if pair.mode == "triage":
            (py_tests_dir / f"test_{pair.case_id}_fixed.py").write_text(
                render_python_fixed_triage_module(pair),
                encoding="utf-8",
            )

    for clean in cleans:
        if clean.lang != "python":
            continue
        (py_tests_dir / f"test_{clean.case_id}.py").write_text(
            render_python_clean_module(clean),
            encoding="utf-8",
        )

    jvm_src_dir = workspace_dir / "jvm_src"
    jvm_classes_dir = workspace_dir / "jvm_classes"
    jvm_src_dir.mkdir(parents=True, exist_ok=True)
    jvm_classes_dir.mkdir(parents=True, exist_ok=True)

    has_jvm_triage = any(p.lang == "jvm" and p.mode == "triage" for p in pairs)
    if has_jvm_triage:
        junit_pkg = jvm_src_dir / "org" / "junit" / "jupiter" / "api"
        junit_pkg.mkdir(parents=True, exist_ok=True)
        (junit_pkg / "Test.java").write_text(JUNIT_TEST_ANNOTATION_STUB, encoding="utf-8")
        (jvm_src_dir / "NativeOrderRunner.java").write_text(
            NATIVE_ORDER_RUNNER_JAVA,
            encoding="utf-8",
        )

    for pair in pairs:
        if pair.lang != "jvm":
            continue
        if not pair.buggy_class_name or not pair.fixed_class_name:
            raise ValueError(f"JVM pair {pair.case_id} missing class names")
        (jvm_src_dir / f"{pair.buggy_class_name}.java").write_text(
            pair.buggy_source,
            encoding="utf-8",
        )
        (jvm_src_dir / f"{pair.fixed_class_name}.java").write_text(
            pair.fixed_source,
            encoding="utf-8",
        )

    for clean in cleans:
        if clean.lang != "jvm":
            continue
        if not clean.class_name:
            raise ValueError(f"JVM clean case {clean.case_id} missing class_name")
        (jvm_src_dir / f"{clean.class_name}.java").write_text(
            clean.source,
            encoding="utf-8",
        )

    store_root = workspace_dir / "stores"
    store_root.mkdir(parents=True, exist_ok=True)
    return MaterializedWorkspace(
        root=workspace_dir,
        py_project_dir=py_project_dir,
        jvm_src_dir=jvm_src_dir,
        jvm_classes_dir=jvm_classes_dir,
        store_root=store_root,
    )


def compile_jvm_sources(
    workspace: MaterializedWorkspace,
    javac_exe: Path,
    env: Dict[str, str],
) -> None:
    """Compile all generated Java sources with debug info into ``jvm_classes_dir``."""
    java_files = sorted(str(p) for p in workspace.jvm_src_dir.rglob("*.java"))
    if not java_files:
        return
    cmd = [str(javac_exe), "-g", "-d", str(workspace.jvm_classes_dir), *java_files]
    proc = subprocess.run(cmd, capture_output=True, text=True, env=env, check=False)
    if proc.returncode != 0:
        raise RuntimeError(
            f"javac compilation failed (exit={proc.returncode}):\n{proc.stderr or proc.stdout}"
        )


def compute_seeds_to_first_fail(data: Dict[str, Any]) -> Optional[int]:
    """Compute 1-based schedule count until the first failing seed."""
    failed = int(data.get("failed", 0))
    if failed <= 0:
        return None

    candidate_seeds: List[int] = []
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


def _collect_run_records(data: Dict[str, Any]) -> List[Dict[str, Any]]:
    records: List[Dict[str, Any]] = []
    first_failure = data.get("firstFailure")
    if isinstance(first_failure, dict):
        records.append(first_failure)
    for key in ("failedRuns", "retainedPassing", "harnessErrorRuns"):
        bucket = data.get(key)
        if isinstance(bucket, list):
            for rec in bucket:
                if isinstance(rec, dict):
                    records.append(rec)
    return records


def _extract_replayable(data: Dict[str, Any]) -> bool:
    if data.get("replayable") is False:
        return False
    for rec in _collect_run_records(data):
        if rec.get("replayable") is False:
            return False
    return True


def _extract_unmanaged_threads(data: Dict[str, Any]) -> int:
    counts = [int(data.get("unmanagedThreadsObserved") or 0)]
    for rec in _collect_run_records(data):
        counts.append(int(rec.get("unmanagedThreadsObserved") or 0))
    return max(counts)


def _compute_rewind_ttff(
    *,
    data: Dict[str, Any],
    seeds_to_first_fail: Optional[int],
    total_schedules: int,
    batch_duration_s: float,
    batch_start_utc: datetime,
) -> Optional[float]:
    if seeds_to_first_fail is None:
        return None

    first_failure = data.get("firstFailure")
    if isinstance(first_failure, dict):
        started_raw = first_failure.get("startedAtUtc")
        dur_ms = first_failure.get("durationMs")
        if isinstance(started_raw, str) and started_raw:
            try:
                started_dt = datetime.fromisoformat(started_raw.replace("Z", "+00:00"))
                end_offset_s = (started_dt - batch_start_utc).total_seconds() + (
                    float(dur_ms or 0) / 1000.0
                )
                if 0.0 < end_offset_s <= batch_duration_s + 0.5:
                    return round(min(end_offset_s, batch_duration_s), 4)
            except ValueError:
                pass

    ratio = float(seeds_to_first_fail) / float(max(1, total_schedules))
    return round(max(0.0001, batch_duration_s * ratio), 4)


def parse_check_json_payload(
    stdout: str,
    exit_code: int,
    *,
    duration_s: float = 0.0,
    batch_start_utc: Optional[datetime] = None,
    expect_failure: bool = False,
) -> RewindOutcome:
    """Parse ``rewind check --json`` stdout into a ``RewindOutcome``."""
    raw = stdout.strip()
    if not raw:
        return RewindOutcome(
            mode="check",
            passed=0,
            failed=0,
            total_schedules=0,
            distinct_schedules=None,
            seeds_to_first_fail=None,
            repro_rate_pct=0.0,
            ttff_s=None,
            duration_s=duration_s,
            replayable=False,
            harness_errors=0,
            unmanaged_threads_observed=0,
            detected=False,
            exit_code=exit_code,
            error=f"empty JSON output (exit={exit_code})",
        )

    data = json.loads(raw)
    passed = int(data.get("passed", 0))
    failed = int(data.get("failed", 0))
    total_schedules = int(data.get("totalSchedules", passed + failed))
    raw_distinct = data.get("distinctSchedules")
    distinct_schedules = int(raw_distinct) if raw_distinct is not None else None
    harness_errors = int(data.get("harnessErrors", 0))
    replayable = _extract_replayable(data)
    unmanaged = _extract_unmanaged_threads(data)
    seeds_to_first_fail = compute_seeds_to_first_fail(data)
    repro_rate_pct = round((100.0 * failed / total_schedules), 2) if total_schedules > 0 else 0.0
    ttff_s = _compute_rewind_ttff(
        data=data,
        seeds_to_first_fail=seeds_to_first_fail,
        total_schedules=total_schedules,
        batch_duration_s=duration_s,
        batch_start_utc=batch_start_utc or datetime.now(timezone.utc),
    )
    detected = (failed > 0 and harness_errors == 0) if expect_failure else (failed > 0)

    return RewindOutcome(
        mode="check",
        passed=passed,
        failed=failed,
        total_schedules=total_schedules,
        distinct_schedules=distinct_schedules,
        seeds_to_first_fail=seeds_to_first_fail,
        repro_rate_pct=repro_rate_pct,
        ttff_s=ttff_s,
        duration_s=round(duration_s, 4),
        replayable=replayable,
        harness_errors=harness_errors,
        unmanaged_threads_observed=unmanaged,
        detected=detected,
        exit_code=exit_code,
    )


def parse_triage_json_payload(
    stdout: str,
    exit_code: int,
    *,
    duration_s: float = 0.0,
    expect_order_dependent: bool = False,
) -> RewindOutcome:
    """Parse ``rewind triage --json`` stdout into a ``RewindOutcome``."""
    raw = stdout.strip()
    if not raw:
        return RewindOutcome(
            mode="triage",
            passed=0,
            failed=0,
            total_schedules=0,
            distinct_schedules=None,
            seeds_to_first_fail=None,
            repro_rate_pct=0.0,
            ttff_s=None,
            duration_s=duration_s,
            replayable=False,
            harness_errors=1,
            unmanaged_threads_observed=0,
            detected=False,
            exit_code=exit_code,
            error=f"empty triage JSON output (exit={exit_code})",
        )

    data = json.loads(raw)
    category = str(data.get("category") or "")
    order_dependent = bool(data.get("orderDependent", False))
    runs_executed = max(1, int(data.get("runsExecuted") or 1))
    isolated_status = data.get("isolatedStatus")
    failing_run_id = data.get("failingRunId")
    zero_steps = bool(data.get("zeroSteps", False))
    unmanaged = int(data.get("unmanagedThreadsObserved") or 0)

    is_harness_error = category == "harness_error"
    harness_errors = 1 if is_harness_error else 0
    replayable = (
        (not is_harness_error)
        and (category != "outside_managed_boundary")
        and (unmanaged == 0)
        and (not zero_steps)
    )

    if expect_order_dependent:
        detected = (category == "order_dependency") and order_dependent and (not is_harness_error)
        failed = 1 if detected else 0
    else:
        false_pos = (
            order_dependent
            or (failing_run_id is not None)
            or (isolated_status not in (None, "pass"))
            or is_harness_error
        )
        detected = false_pos
        failed = 1 if false_pos else 0

    passed = max(0, runs_executed - failed)
    seeds_to_first_fail = runs_executed if failed > 0 else None
    repro_rate_pct = round(100.0 * failed / runs_executed, 2)
    ttff_s = round(duration_s, 4) if failed > 0 else None

    return RewindOutcome(
        mode="triage",
        passed=passed,
        failed=failed,
        total_schedules=runs_executed,
        distinct_schedules=runs_executed,
        seeds_to_first_fail=seeds_to_first_fail,
        repro_rate_pct=repro_rate_pct,
        ttff_s=ttff_s,
        duration_s=round(duration_s, 4),
        replayable=replayable,
        harness_errors=harness_errors,
        unmanaged_threads_observed=unmanaged,
        detected=detected,
        exit_code=exit_code,
        triage_category=category,
        order_dependent=order_dependent,
    )


def _run_rewind_subcommand(
    *,
    cmd: List[str],
    cwd: Path,
    env: Optional[Dict[str, str]],
    parser_mode: str,
    expect_failure: bool,
) -> RewindOutcome:
    t0_utc = datetime.now(timezone.utc)
    t0 = time.monotonic()
    proc = subprocess.run(
        cmd,
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    duration_s = time.monotonic() - t0
    try:
        if parser_mode == "triage":
            outcome = parse_triage_json_payload(
                proc.stdout,
                proc.returncode,
                duration_s=duration_s,
                expect_order_dependent=expect_failure,
            )
        else:
            outcome = parse_check_json_payload(
                proc.stdout,
                proc.returncode,
                duration_s=duration_s,
                batch_start_utc=t0_utc,
                expect_failure=expect_failure,
            )
    except json.JSONDecodeError as exc:
        err_detail = proc.stderr.strip() or proc.stdout.strip() or str(exc)
        return RewindOutcome(
            mode=parser_mode,
            passed=0,
            failed=0,
            total_schedules=0,
            distinct_schedules=None,
            seeds_to_first_fail=None,
            repro_rate_pct=0.0,
            ttff_s=None,
            duration_s=round(duration_s, 4),
            replayable=False,
            harness_errors=1,
            unmanaged_threads_observed=0,
            detected=False,
            exit_code=proc.returncode,
            error=f"invalid JSON output (exit={proc.returncode}): {err_detail}",
        )

    if outcome.error and proc.stderr.strip():
        return RewindOutcome(
            mode=outcome.mode,
            passed=outcome.passed,
            failed=outcome.failed,
            total_schedules=outcome.total_schedules,
            distinct_schedules=outcome.distinct_schedules,
            seeds_to_first_fail=outcome.seeds_to_first_fail,
            repro_rate_pct=outcome.repro_rate_pct,
            ttff_s=outcome.ttff_s,
            duration_s=outcome.duration_s,
            replayable=outcome.replayable,
            harness_errors=outcome.harness_errors,
            unmanaged_threads_observed=outcome.unmanaged_threads_observed,
            detected=outcome.detected,
            exit_code=outcome.exit_code,
            triage_category=outcome.triage_category,
            order_dependent=outcome.order_dependent,
            error=f"{outcome.error}: {proc.stderr.strip()}",
        )
    return outcome


def run_native_trials(
    *,
    cmd: Sequence[str],
    cwd: Path,
    env: Optional[Dict[str, str]],
    runs: int,
    jobs: int,
) -> NativeOutcome:
    """Execute ``runs`` uninstrumented fresh-subprocess trials with bounded parallelism."""
    t0 = time.monotonic()
    results_by_idx: Dict[int, Tuple[int, float]] = {}

    def _one(idx: int) -> Tuple[int, int, float]:
        proc = subprocess.run(
            list(cmd),
            cwd=str(cwd),
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        return idx, proc.returncode, time.monotonic() - t0

    with ThreadPoolExecutor(max_workers=max(1, jobs)) as pool:
        futures = [pool.submit(_one, i) for i in range(1, runs + 1)]
        for fut in as_completed(futures):
            idx, rc, elapsed = fut.result()
            results_by_idx[idx] = (rc, elapsed)

    failed_indices = [idx for idx in range(1, runs + 1) if results_by_idx[idx][0] != 0]
    failed = len(failed_indices)
    runs_to_first_fail = min(failed_indices) if failed_indices else None
    ttff_s = (
        round(min(results_by_idx[idx][1] for idx in failed_indices), 4)
        if failed_indices
        else None
    )
    repro_rate_pct = round(100.0 * failed / runs, 2) if runs > 0 else 0.0

    return NativeOutcome(
        runs=runs,
        failed=failed,
        repro_rate_pct=repro_rate_pct,
        runs_to_first_fail=runs_to_first_fail,
        ttff_s=ttff_s,
    )


def _build_rewind_check_cmd(
    *,
    rewind_bin: Path,
    store_dir: Path,
    seeds: int,
    jobs: int,
    lang: str,
    target: str,
    extra_cli_args: Sequence[str],
    python_flags: Sequence[str],
    jvm_cp: Optional[Path],
    agent_jar: Optional[Path],
) -> List[str]:
    cmd: List[str] = [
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
    ]
    if lang == "python":
        cmd.extend(["--runtime", "python", *python_flags])
    else:
        cmd.extend(["--runtime", "jvm"])
        if jvm_cp is not None:
            cmd.extend(["--cp", str(jvm_cp)])
        if agent_jar is not None:
            cmd.extend(["--agent-jar", str(agent_jar)])
    cmd.extend(extra_cli_args)
    cmd.append(target)
    return cmd


def _build_rewind_triage_cmd(
    *,
    rewind_bin: Path,
    store_dir: Path,
    lang: str,
    target: str,
    python_flags: Sequence[str],
    jvm_cp: Optional[Path],
    agent_jar: Optional[Path],
) -> List[str]:
    cmd: List[str] = [
        str(rewind_bin),
        "triage",
        "--store",
        str(store_dir),
        "--order-seeds",
        "3",
        "--json",
    ]
    if lang == "python":
        cmd.extend(["--runtime", "python", *python_flags])
    else:
        cmd.extend(["--runtime", "jvm"])
        if jvm_cp is not None:
            cmd.extend(["--cp", str(jvm_cp)])
        if agent_jar is not None:
            cmd.extend(["--agent-jar", str(agent_jar)])
    cmd.extend(["--", target])
    return cmd


def run_pair_case(
    *,
    case: PairCase,
    workspace: MaterializedWorkspace,
    rewind_bin: Path,
    python_flags: Sequence[str],
    native_python: Optional[Path],
    java_exe: Optional[Path],
    java_env: Optional[Dict[str, str]],
    agent_jar: Optional[Path],
    native_runs: int,
    rewind_seeds: int,
    jobs: int,
) -> PairResult:
    """Execute native baseline and Rewind verification for a buggy/fixed pair."""
    if case.lang == "python":
        if native_python is None:
            raise RuntimeError("Python pytest interpreter required for native Python baseline")
        cwd = workspace.py_project_dir
        exec_env = None
        if case.mode == "triage":
            buggy_target = f"tests/test_{case.case_id}.py"
            fixed_target = f"tests/test_{case.case_id}_fixed.py"
            buggy_native_cmd = [str(native_python), "-m", "pytest", "-q", buggy_target]
            fixed_native_cmd = [str(native_python), "-m", "pytest", "-q", fixed_target]
        else:
            buggy_target = f"tests/test_{case.case_id}.py::test_buggy"
            fixed_target = f"tests/test_{case.case_id}.py::test_fixed"
            buggy_native_cmd = [str(native_python), "-m", "pytest", "-q", buggy_target]
            fixed_native_cmd = [str(native_python), "-m", "pytest", "-q", fixed_target]
    else:
        if java_exe is None:
            raise RuntimeError("JDK java executable required for JVM cases")
        assert case.buggy_class_name and case.fixed_class_name
        cwd = workspace.root
        exec_env = java_env
        buggy_target = case.buggy_class_name
        fixed_target = case.fixed_class_name
        if case.mode == "triage":
            buggy_native_cmd = [
                str(java_exe),
                "-cp",
                str(workspace.jvm_classes_dir),
                "NativeOrderRunner",
                buggy_target,
            ]
            fixed_native_cmd = [
                str(java_exe),
                "-cp",
                str(workspace.jvm_classes_dir),
                "NativeOrderRunner",
                fixed_target,
            ]
        else:
            buggy_native_cmd = [
                str(java_exe),
                "-cp",
                str(workspace.jvm_classes_dir),
                buggy_target,
            ]
            fixed_native_cmd = [
                str(java_exe),
                "-cp",
                str(workspace.jvm_classes_dir),
                fixed_target,
            ]

    buggy_native = run_native_trials(
        cmd=buggy_native_cmd,
        cwd=cwd,
        env=exec_env,
        runs=native_runs,
        jobs=jobs,
    )
    fixed_native = run_native_trials(
        cmd=fixed_native_cmd,
        cwd=cwd,
        env=exec_env,
        runs=native_runs,
        jobs=jobs,
    )

    if case.mode == "triage":
        buggy_rw_cmd = _build_rewind_triage_cmd(
            rewind_bin=rewind_bin,
            store_dir=workspace.store_root / f"{case.case_id}-buggy",
            lang=case.lang,
            target=buggy_target,
            python_flags=python_flags,
            jvm_cp=workspace.jvm_classes_dir if case.lang == "jvm" else None,
            agent_jar=agent_jar if case.lang == "jvm" else None,
        )
        fixed_rw_cmd = _build_rewind_triage_cmd(
            rewind_bin=rewind_bin,
            store_dir=workspace.store_root / f"{case.case_id}-fixed",
            lang=case.lang,
            target=fixed_target,
            python_flags=python_flags,
            jvm_cp=workspace.jvm_classes_dir if case.lang == "jvm" else None,
            agent_jar=agent_jar if case.lang == "jvm" else None,
        )
    else:
        buggy_rw_cmd = _build_rewind_check_cmd(
            rewind_bin=rewind_bin,
            store_dir=workspace.store_root / f"{case.case_id}-buggy",
            seeds=rewind_seeds,
            jobs=jobs,
            lang=case.lang,
            target=buggy_target,
            extra_cli_args=case.extra_cli_args,
            python_flags=python_flags,
            jvm_cp=workspace.jvm_classes_dir if case.lang == "jvm" else None,
            agent_jar=agent_jar if case.lang == "jvm" else None,
        )
        fixed_rw_cmd = _build_rewind_check_cmd(
            rewind_bin=rewind_bin,
            store_dir=workspace.store_root / f"{case.case_id}-fixed",
            seeds=rewind_seeds,
            jobs=jobs,
            lang=case.lang,
            target=fixed_target,
            extra_cli_args=case.extra_cli_args,
            python_flags=python_flags,
            jvm_cp=workspace.jvm_classes_dir if case.lang == "jvm" else None,
            agent_jar=agent_jar if case.lang == "jvm" else None,
        )

    buggy_rewind = _run_rewind_subcommand(
        cmd=buggy_rw_cmd,
        cwd=cwd,
        env=exec_env,
        parser_mode=case.mode,
        expect_failure=True,
    )
    fixed_rewind = _run_rewind_subcommand(
        cmd=fixed_rw_cmd,
        cwd=cwd,
        env=exec_env,
        parser_mode=case.mode,
        expect_failure=False,
    )

    return PairResult(
        case_id=case.case_id,
        lang=case.lang,
        category=case.category,
        corpus_ref=case.corpus_ref,
        description=case.description,
        mode=case.mode,
        buggy_native=buggy_native,
        buggy_rewind=buggy_rewind,
        fixed_native=fixed_native,
        fixed_rewind=fixed_rewind,
    )


def run_clean_case(
    *,
    case: CleanCase,
    workspace: MaterializedWorkspace,
    rewind_bin: Path,
    python_flags: Sequence[str],
    native_python: Optional[Path],
    java_exe: Optional[Path],
    java_env: Optional[Dict[str, str]],
    agent_jar: Optional[Path],
    native_runs: int,
    rewind_seeds: int,
    jobs: int,
) -> CleanResult:
    """Execute native baseline and Rewind verification for a clean integration test."""
    if case.lang == "python":
        if native_python is None:
            raise RuntimeError("Python pytest interpreter required for native Python baseline")
        cwd = workspace.py_project_dir
        exec_env = None
        target = f"tests/test_{case.case_id}.py::test_clean"
        native_cmd = [str(native_python), "-m", "pytest", "-q", target]
    else:
        if java_exe is None:
            raise RuntimeError("JDK java executable required for JVM cases")
        assert case.class_name
        cwd = workspace.root
        exec_env = java_env
        target = case.class_name
        native_cmd = [str(java_exe), "-cp", str(workspace.jvm_classes_dir), target]

    native_outcome = run_native_trials(
        cmd=native_cmd,
        cwd=cwd,
        env=exec_env,
        runs=native_runs,
        jobs=jobs,
    )
    rw_cmd = _build_rewind_check_cmd(
        rewind_bin=rewind_bin,
        store_dir=workspace.store_root / f"clean-{case.case_id}",
        seeds=rewind_seeds,
        jobs=jobs,
        lang=case.lang,
        target=target,
        extra_cli_args=case.extra_cli_args,
        python_flags=python_flags,
        jvm_cp=workspace.jvm_classes_dir if case.lang == "jvm" else None,
        agent_jar=agent_jar if case.lang == "jvm" else None,
    )
    rewind_outcome = _run_rewind_subcommand(
        cmd=rw_cmd,
        cwd=cwd,
        env=exec_env,
        parser_mode="check",
        expect_failure=False,
    )

    return CleanResult(
        case_id=case.case_id,
        lang=case.lang,
        corpus_ref=case.corpus_ref,
        description=case.description,
        native=native_outcome,
        rewind=rewind_outcome,
    )


def _is_clean_rewind_pass(outcome: RewindOutcome) -> bool:
    return (
        outcome.error is None
        and outcome.failed == 0
        and outcome.harness_errors == 0
        and outcome.replayable
        and outcome.unmanaged_threads_observed == 0
    )


def compute_aggregate_metrics(
    pair_results: Sequence[PairResult],
    clean_results: Sequence[CleanResult],
) -> Dict[str, Any]:
    """Compute summary KPIs across buggy/fixed pairs and clean integration cases."""
    correct_outcomes: List[RewindOutcome] = [
        *[r.fixed_rewind for r in pair_results],
        *[c.rewind for c in clean_results],
    ]
    clean_passes = sum(1 for out in correct_outcomes if _is_clean_rewind_pass(out))
    clean_run_rate_pct = (
        round(100.0 * clean_passes / len(correct_outcomes), 2) if correct_outcomes else 100.0
    )

    n_pairs = len(pair_results)
    rewind_detected = [
        r for r in pair_results if r.buggy_rewind.error is None and r.buggy_rewind.detected
    ]
    native_detected = [r for r in pair_results if r.buggy_native.failed > 0]

    buggy_detection_rate_rewind_pct = (
        round(100.0 * len(rewind_detected) / n_pairs, 2) if n_pairs else 0.0
    )
    buggy_detection_rate_native_pct = (
        round(100.0 * len(native_detected) / n_pairs, 2) if n_pairs else 0.0
    )

    mean_rewind_repro_rate_pct = (
        round(sum(r.buggy_rewind.repro_rate_pct for r in pair_results) / n_pairs, 2)
        if n_pairs
        else 0.0
    )
    mean_native_repro_rate_pct = (
        round(sum(r.buggy_native.repro_rate_pct for r in pair_results) / n_pairs, 2)
        if n_pairs
        else 0.0
    )

    rw_ttffs = [
        r.buggy_rewind.ttff_s for r in pair_results if r.buggy_rewind.ttff_s is not None
    ]
    nat_ttffs = [
        r.buggy_native.ttff_s for r in pair_results if r.buggy_native.ttff_s is not None
    ]
    rw_seeds = [
        r.buggy_rewind.seeds_to_first_fail
        for r in pair_results
        if r.buggy_rewind.seeds_to_first_fail is not None
    ]

    median_rewind_ttff_s = round(float(statistics.median(rw_ttffs)), 4) if rw_ttffs else None
    median_native_ttff_s = round(float(statistics.median(nat_ttffs)), 4) if nat_ttffs else None
    median_rewind_seeds_to_first_fail = (
        round(float(statistics.median(rw_seeds)), 2) if rw_seeds else None
    )

    fixed_false_alarms = sum(
        1
        for r in pair_results
        if r.fixed_rewind.failed > 0 or r.fixed_rewind.error is not None
    )
    false_alarm_rate_pct = (
        round(100.0 * fixed_false_alarms / n_pairs, 2) if n_pairs else 0.0
    )

    all_outcomes: Iterable[RewindOutcome] = (
        *[r.buggy_rewind for r in pair_results],
        *[r.fixed_rewind for r in pair_results],
        *[c.rewind for c in clean_results],
    )
    total_harness_errors = sum(out.harness_errors for out in all_outcomes)

    return {
        "total_pairs": n_pairs,
        "total_clean_cases": len(clean_results),
        "clean_run_rate_pct": clean_run_rate_pct,
        "buggy_detected_rewind": len(rewind_detected),
        "buggy_detected_native": len(native_detected),
        "buggy_detection_rate_rewind_pct": buggy_detection_rate_rewind_pct,
        "buggy_detection_rate_native_pct": buggy_detection_rate_native_pct,
        "mean_rewind_repro_rate_pct": mean_rewind_repro_rate_pct,
        "mean_native_repro_rate_pct": mean_native_repro_rate_pct,
        "median_rewind_ttff_s": median_rewind_ttff_s,
        "median_native_ttff_s": median_native_ttff_s,
        "median_rewind_seeds_to_first_fail": median_rewind_seeds_to_first_fail,
        "fixed_false_alarms": fixed_false_alarms,
        "false_alarm_rate_pct": false_alarm_rate_pct,
        "total_harness_errors": total_harness_errors,
    }


def _native_to_dict(outcome: NativeOutcome) -> Dict[str, Any]:
    data: Dict[str, Any] = {
        "runs": outcome.runs,
        "failed": outcome.failed,
        "repro_rate_pct": outcome.repro_rate_pct,
        "runs_to_first_fail": outcome.runs_to_first_fail,
        "ttff_s": outcome.ttff_s,
    }
    if outcome.error is not None:
        data["error"] = outcome.error
    return data


def _rewind_to_dict(outcome: RewindOutcome) -> Dict[str, Any]:
    data: Dict[str, Any] = {
        "mode": outcome.mode,
        "passed": outcome.passed,
        "failed": outcome.failed,
        "total_schedules": outcome.total_schedules,
        "distinct_schedules": outcome.distinct_schedules,
        "seeds_to_first_fail": outcome.seeds_to_first_fail,
        "repro_rate_pct": outcome.repro_rate_pct,
        "ttff_s": outcome.ttff_s,
        "duration_s": outcome.duration_s,
        "replayable": outcome.replayable,
        "harness_errors": outcome.harness_errors,
        "unmanaged_threads_observed": outcome.unmanaged_threads_observed,
        "detected": outcome.detected,
        "exit_code": outcome.exit_code,
    }
    if outcome.triage_category is not None:
        data["triage_category"] = outcome.triage_category
    if outcome.order_dependent is not None:
        data["order_dependent"] = outcome.order_dependent
    if outcome.error is not None:
        data["error"] = outcome.error
    return data


def build_json_report(
    pair_results: Sequence[PairResult],
    clean_results: Sequence[CleanResult],
    *,
    native_runs: int,
    rewind_seeds: int,
    jobs: int,
    lang: str,
    rewind_bin: str,
) -> Dict[str, Any]:
    """Build complete machine-readable JSON report dictionary."""
    summary = compute_aggregate_metrics(pair_results, clean_results)
    return {
        "config": {
            "rewind_bin": rewind_bin,
            "native_runs": native_runs,
            "rewind_seeds": rewind_seeds,
            "jobs": jobs,
            "lang": lang,
        },
        "summary": summary,
        "pair_results": [
            {
                "case_id": r.case_id,
                "lang": r.lang,
                "category": r.category,
                "corpus_ref": r.corpus_ref,
                "description": r.description,
                "mode": r.mode,
                "buggy_native": _native_to_dict(r.buggy_native),
                "buggy_rewind": _rewind_to_dict(r.buggy_rewind),
                "fixed_native": _native_to_dict(r.fixed_native),
                "fixed_rewind": _rewind_to_dict(r.fixed_rewind),
            }
            for r in pair_results
        ],
        "clean_results": [
            {
                "case_id": c.case_id,
                "lang": c.lang,
                "corpus_ref": c.corpus_ref,
                "description": c.description,
                "native": _native_to_dict(c.native),
                "rewind": _rewind_to_dict(c.rewind),
            }
            for c in clean_results
        ],
    }


def _fmt_opt(val: Optional[Any], suffix: str = "") -> str:
    return f"{val}{suffix}" if val is not None else "-"


def format_markdown_report(
    pair_results: Sequence[PairResult],
    clean_results: Sequence[CleanResult],
    *,
    summary: Dict[str, Any],
    native_runs: int,
    rewind_seeds: int,
) -> str:
    """Render Summary KPI block + Pair Table + Clean Integration Table in Markdown."""
    lines: List[str] = [
        "# IDoFT / Public-Corpus Concurrency Benchmark Report",
        "",
        f"Configuration: `native_runs={native_runs}`, `rewind_seeds={rewind_seeds}`",
        "",
        "## Summary KPIs",
        "",
        "| Metric | Value |",
        "| --- | --- |",
        f"| Clean-Run Rate (fixed + clean) | {summary['clean_run_rate_pct']:.2f}% |",
        f"| Buggy Detection Rate (Rewind) | {summary['buggy_detection_rate_rewind_pct']:.2f}% ({summary['buggy_detected_rewind']}/{summary['total_pairs']}) |",
        f"| Buggy Detection Rate (Native) | {summary['buggy_detection_rate_native_pct']:.2f}% ({summary['buggy_detected_native']}/{summary['total_pairs']}) |",
        f"| Mean Repro Rate (Rewind vs Native) | {summary['mean_rewind_repro_rate_pct']:.2f}% vs {summary['mean_native_repro_rate_pct']:.2f}% |",
        f"| Median Rewind TTFF (s) | {_fmt_opt(summary['median_rewind_ttff_s'], 's')} |",
        f"| Median Native TTFF (s) | {_fmt_opt(summary['median_native_ttff_s'], 's')} |",
        f"| Median Rewind Seeds to 1st Fail | {_fmt_opt(summary['median_rewind_seeds_to_first_fail'])} |",
        f"| False Alarm Rate (Fixed) | {summary['false_alarm_rate_pct']:.2f}% ({summary['fixed_false_alarms']}/{summary['total_pairs']}) |",
        f"| Total Harness Errors | {summary['total_harness_errors']} |",
        "",
        "## Buggy / Fixed Pairs",
        "",
        "| Case | Lang | Category | Mode | Buggy Native Fail | Buggy Rewind | Rewind Seeds to 1st Fail | Rewind TTFF | Fixed False Pos | Replayable |",
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    for r in pair_results:
        rw_buggy_label = (
            f"err ({r.buggy_rewind.error[:32]})"
            if r.buggy_rewind.error
            else f"{r.buggy_rewind.failed}/{r.buggy_rewind.total_schedules} ({r.buggy_rewind.repro_rate_pct:.1f}%)"
        )
        nat_buggy_label = (
            f"{r.buggy_native.failed}/{r.buggy_native.runs} ({r.buggy_native.repro_rate_pct:.1f}%)"
        )
        replayable_ok = r.buggy_rewind.replayable and r.fixed_rewind.replayable
        lines.append(
            f"| {r.case_id} | {r.lang} | {r.category} | {r.mode} | {nat_buggy_label} "
            f"| {rw_buggy_label} | {_fmt_opt(r.buggy_rewind.seeds_to_first_fail)} "
            f"| {_fmt_opt(r.buggy_rewind.ttff_s, 's')} | {r.fixed_rewind.failed} "
            f"| {'yes' if replayable_ok else 'no'} |"
        )

    lines.extend(
        [
            "",
            "## Clean Integration Patterns",
            "",
            "| Case | Lang | Corpus Ref | Native Fail | Rewind Fail | Harness Errors | Unmanaged Threads | Replayable |",
            "| --- | --- | --- | --- | --- | --- | --- | --- |",
        ]
    )
    for c in clean_results:
        rw_label = (
            f"err ({c.rewind.error[:32]})"
            if c.rewind.error
            else f"{c.rewind.failed}/{c.rewind.total_schedules}"
        )
        lines.append(
            f"| {c.case_id} | {c.lang} | {c.corpus_ref} "
            f"| {c.native.failed}/{c.native.runs} | {rw_label} "
            f"| {c.rewind.harness_errors} | {c.rewind.unmanaged_threads_observed} "
            f"| {'yes' if c.rewind.replayable else 'no'} |"
        )
    return "\n".join(lines)


def has_strict_failure(
    pair_results: Sequence[PairResult],
    clean_results: Sequence[CleanResult],
) -> bool:
    """Evaluate --strict pass/fail criteria across all pair and clean results."""
    for r in pair_results:
        if r.buggy_rewind.error is not None or not r.buggy_rewind.detected:
            return True
        if r.fixed_rewind.error is not None or r.fixed_rewind.failed > 0:
            return True
        if not r.buggy_rewind.replayable or not r.fixed_rewind.replayable:
            return True
        if r.buggy_rewind.harness_errors > 0 or r.fixed_rewind.harness_errors > 0:
            return True
    for c in clean_results:
        if c.rewind.error is not None or c.rewind.failed > 0:
            return True
        if not c.rewind.replayable or c.rewind.harness_errors > 0:
            return True
    return False


def parse_args(argv: Optional[Sequence[str]] = None) -> argparse.Namespace:
    """Parse CLI arguments for the IDoFT-style benchmark runner."""
    parser = argparse.ArgumentParser(
        description="Run Rewind's external public-corpus / IDoFT-style benchmark suite."
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Print machine-readable JSON summary to stdout instead of Markdown.",
    )
    parser.add_argument(
        "--out",
        default=None,
        help="Optional output file path (JSON if --json is set or path ends with .json, else Markdown).",
    )
    parser.add_argument(
        "--native-runs",
        type=int,
        default=30,
        help="Number of uninstrumented native rerun trials per target (default: 30).",
    )
    parser.add_argument(
        "--rewind-seeds",
        type=int,
        default=50,
        help="Number of deterministic Rewind schedules per check target (default: 50).",
    )
    parser.add_argument(
        "--lang",
        choices=("all", "python", "jvm"),
        default="all",
        help="Target language filter (default: all).",
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=2,
        help="Parallel worker jobs for native batches and Rewind check (default: 2).",
    )
    parser.add_argument(
        "--rewind-bin",
        default=None,
        help="Path to the rewind CLI binary (auto-detected if omitted).",
    )
    parser.add_argument(
        "--agent-jar",
        default=None,
        help="Path to rewind-agent-all.jar (auto-detected if omitted).",
    )
    parser.add_argument(
        "--python",
        default=None,
        help="Optional Python executable path passed through to Rewind and native pytest.",
    )
    parser.add_argument(
        "--venv",
        default=None,
        help="Optional virtualenv path passed through to Rewind and native pytest.",
    )
    parser.add_argument(
        "--categories",
        default=None,
        help="Optional comma-separated category filter.",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="Exit 1 if any buggy case is missed, any fixed/clean case fails, replayable is False, or harnessErrors > 0.",
    )
    parser.add_argument(
        "--keep-temp",
        action="store_true",
        help="Preserve the materialized temporary benchmark workspace.",
    )
    return parser.parse_args(argv)


def main(argv: Optional[Sequence[str]] = None) -> int:
    """Execute the IDoFT benchmark runner CLI."""
    args = parse_args(argv)
    if args.native_runs < 1:
        raise SystemExit("--native-runs must be >= 1")
    if args.rewind_seeds < 1:
        raise SystemExit("--rewind-seeds must be >= 1")
    if args.jobs < 1:
        raise SystemExit("--jobs must be >= 1")

    repo_root = default_repo_root()
    pairs, cleans = select_cases(lang=args.lang, categories_arg=args.categories)
    if not pairs and not cleans:
        raise SystemExit("No benchmark cases selected")

    rewind_bin = find_rewind_binary(args.rewind_bin, repo_root=repo_root)
    needs_python = any(c.lang == "python" for c in pairs) or any(c.lang == "python" for c in cleans)
    needs_jvm = any(c.lang == "jvm" for c in pairs) or any(c.lang == "jvm" for c in cleans)

    python_flags = resolve_python_flags(args.python, args.venv, repo_root=repo_root) if needs_python else []
    native_python = resolve_native_python(args.python, args.venv, repo_root=repo_root) if needs_python else None
    if needs_python and native_python is None:
        raise RuntimeError(
            "Could not locate a Python interpreter with pytest for native reruns. Pass --venv or --python."
        )

    javac_exe: Optional[Path] = None
    java_exe: Optional[Path] = None
    java_env: Optional[Dict[str, str]] = None
    agent_jar: Optional[Path] = None
    if needs_jvm:
        javac_exe, java_exe, java_env = find_java_toolchain()
        agent_jar = find_agent_jar(args.agent_jar, repo_root=repo_root)
    elif args.agent_jar:
        agent_jar = find_agent_jar(args.agent_jar, repo_root=repo_root)

    tmp_dir = Path(tempfile.mkdtemp(prefix="rewind-idoft-"))
    try:
        workspace = materialize_workspace(tmp_dir, pairs, cleans, repo_root=repo_root)
        if needs_jvm and javac_exe is not None and java_env is not None:
            compile_jvm_sources(workspace, javac_exe, java_env)

        pair_results = [
            run_pair_case(
                case=pair,
                workspace=workspace,
                rewind_bin=rewind_bin,
                python_flags=python_flags,
                native_python=native_python,
                java_exe=java_exe,
                java_env=java_env,
                agent_jar=agent_jar,
                native_runs=args.native_runs,
                rewind_seeds=args.rewind_seeds,
                jobs=args.jobs,
            )
            for pair in pairs
        ]
        clean_results = [
            run_clean_case(
                case=clean,
                workspace=workspace,
                rewind_bin=rewind_bin,
                python_flags=python_flags,
                native_python=native_python,
                java_exe=java_exe,
                java_env=java_env,
                agent_jar=agent_jar,
                native_runs=args.native_runs,
                rewind_seeds=args.rewind_seeds,
                jobs=args.jobs,
            )
            for clean in cleans
        ]
    finally:
        if args.keep_temp:
            print(f"[idoft-benchmark] Kept temp workspace at: {tmp_dir}", file=sys.stderr)
        else:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    report = build_json_report(
        pair_results,
        clean_results,
        native_runs=args.native_runs,
        rewind_seeds=args.rewind_seeds,
        jobs=args.jobs,
        lang=args.lang,
        rewind_bin=str(rewind_bin),
    )
    json_text = json.dumps(report, indent=2)
    markdown_text = format_markdown_report(
        pair_results,
        clean_results,
        summary=report["summary"],
        native_runs=args.native_runs,
        rewind_seeds=args.rewind_seeds,
    )

    if args.out:
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        write_json = args.json or out_path.suffix.lower() == ".json"
        out_path.write_text((json_text if write_json else markdown_text) + "\n", encoding="utf-8")

    if args.json:
        print(json_text)
    else:
        print(markdown_text)

    if args.strict and has_strict_failure(pair_results, clean_results):
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
