"""Hermetic unit and integration tests for rewindpy PRNG, codecs, replay, fork, and primitives."""

from __future__ import annotations

import concurrent.futures
import hashlib
import json
import queue
import random
import secrets
import threading
import uuid
from pathlib import Path

import pytest

import rewindpy
from rewindpy.prng import SplitMix64, next_bound, next_u64, python_hash_seed
from rewindpy.protocol import (
    DECISION_CLOCK_JUMP,
    DECISION_THREAD_EXIT,
    DECISION_UNBLOCK,
    DECISION_YIELD,
    EventWriter,
    ScheduleWriter,
    compute_event_hash,
    read_schedule_bin,
)
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler


def test_splitmix64_exact_vectors() -> None:
    # Exact bit-for-bit SplitMix64 vectors for seed=0 and seed=42
    s1, v1 = next_u64(0)
    assert s1 == 0x9E3779B97F4A7C15
    assert v1 == 0xE220A8397B1DCDAF

    s2, v2 = next_u64(s1)
    assert s2 == 0x3C6EF372FE94F82A
    assert v2 == 0x6E789E6AA1B965F4

    rng = SplitMix64(42)
    assert rng.next_u64() == next_u64(42)[1]
    _, b = next_bound(42, 7)
    assert 0 <= b < 7
    assert 1 <= python_hash_seed(42) <= 4294967295


def test_schedule_bin_leb128_roundtrip(tmp_path: Path) -> None:
    sched_path = tmp_path / "schedule.bin"
    w = ScheduleWriter(sched_path, seed=123456789)
    w.write_decision(0, DECISION_YIELD)
    w.write_decision(130, DECISION_CLOCK_JUMP, 10_000_000)
    w.write_decision(2, DECISION_UNBLOCK)
    w.write_decision(1, DECISION_THREAD_EXIT)
    w.close()

    header, decisions = read_schedule_bin(sched_path)
    assert header.version == 1
    assert header.flags == 0
    assert header.seed == 123456789
    assert len(decisions) == 4
    assert (decisions[0].thread_id, decisions[0].decision_kind, decisions[0].clock_advance_ns) == (0, DECISION_YIELD, None)
    assert (decisions[1].thread_id, decisions[1].decision_kind, decisions[1].clock_advance_ns) == (130, DECISION_CLOCK_JUMP, 10_000_000)
    assert (decisions[2].thread_id, decisions[2].decision_kind, decisions[2].clock_advance_ns) == (2, DECISION_UNBLOCK, None)
    assert (decisions[3].thread_id, decisions[3].decision_kind, decisions[3].clock_advance_ns) == (1, DECISION_THREAD_EXIT, None)


def test_events_jsonl_canonical_and_hash(tmp_path: Path) -> None:
    ev_path = tmp_path / "events.jsonl"
    ew = EventWriter(ev_path)
    ew.emit(step=0, t=0, tid="T0", kind="RUN_START", op="start", loc="", res="", detail="seed=1")
    ew.emit(step=1, t=500, tid="T0", kind="STEP", op="line", loc="tests/a.py:10", res="lock:1", detail="")
    eh = ew.close()

    raw = ev_path.read_bytes()
    expected_hash = f"sha256:{hashlib.sha256(raw).hexdigest()}"
    assert eh == expected_hash
    assert compute_event_hash(ev_path) == expected_hash

    lines = ev_path.read_text(encoding="utf-8").splitlines()
    assert lines[0] == '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"seed=1"}'
    assert list(json.loads(lines[0]).keys()) == ["step", "t", "tid", "kind", "op", "loc", "res", "detail"]


def test_replay_and_fork_determinism(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    from tests import test_counter

    project_root = Path(__file__).resolve().parent.parent

    # Find a failing seed for test_counter_buggy
    failing_seed = None
    failing_dir = None
    for s in range(30):
        rdir = tmp_path / f"search-{s}"
        res = RewindSession(
            run_dir=rdir,
            mode="run",
            strategy="pct",
            seed=s,
            depth=3,
            include_paths=[project_root],
            project_root=project_root,
        ).run(test_counter.test_counter_buggy)
        if res.status == "fail":
            failing_seed = s
            failing_dir = rdir
            failing_res = res
            break

    assert failing_seed is not None and failing_dir is not None

    # 20x replay must produce byte-identical eventHash and schedule.bin
    orig_sched_bytes = (failing_dir / "schedule.bin").read_bytes()
    for i in range(20):
        rep_dir = tmp_path / f"replay-{i}"
        rep_res = RewindSession(
            run_dir=rep_dir,
            mode="replay",
            strategy="pct",
            seed=failing_seed,
            depth=3,
            include_paths=[project_root],
            project_root=project_root,
            parent_schedule_path=failing_dir / "schedule.bin",
        ).run(test_counter.test_counter_buggy)
        assert rep_res.status == "fail"
        assert rep_res.event_hash == failing_res.event_hash
        assert (rep_dir / "schedule.bin").read_bytes() == orig_sched_bytes

    # Fork from step 1 should replay step 1 identically and explore fresh suffix
    fork_dir = tmp_path / "fork-1"
    fork_res = RewindSession(
        run_dir=fork_dir,
        mode="fork",
        strategy="random",
        seed=999,
        fork_from_step=1,
        include_paths=[project_root],
        project_root=project_root,
        parent_schedule_path=failing_dir / "schedule.bin",
    ).run(test_counter.test_counter_buggy)
    assert fork_res.steps >= 1
    _, orig_decs = read_schedule_bin(failing_dir / "schedule.bin")
    _, fork_decs = read_schedule_bin(fork_dir / "schedule.bin")
    assert fork_decs[0] == orig_decs[0]


def test_cooperative_primitives_and_deterministic_rng(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    def exercise() -> None:
        # RLock + Condition + Queue + SimpleQueue + Semaphore + Event + Barrier + ThreadPoolExecutor + uuid/secrets
        rl = threading.RLock()
        with rl:
            with rl:
                pass

        q: queue.Queue[int] = queue.Queue()
        sq: queue.SimpleQueue[int] = queue.SimpleQueue()
        ev = threading.Event()
        sem = threading.BoundedSemaphore(1)
        barrier = threading.Barrier(2)

        def worker() -> None:
            with sem:
                sq.put(42)
            barrier.wait()
            ev.set()
            q.put(99)

        t = threading.Thread(target=worker)
        t.start()
        barrier.wait()
        assert ev.wait(timeout=1.0)
        assert sq.get(timeout=1.0) == 42
        assert q.get(timeout=1.0) == 99
        t.join()

        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            futs = [pool.submit(lambda x: x * 2, i) for i in range(4)]
            assert [f.result() for f in futs] == [0, 2, 4, 6]

        _ = uuid.uuid4()
        _ = secrets.token_bytes(16)
        _ = secrets.randbelow(10)
        _ = secrets.choice(["a", "b", "c"])
        _ = random.randint(1, 100)

    r1 = RewindSession(
        run_dir=tmp_path / "prim-1",
        mode="run",
        strategy="pct",
        seed=77,
        include_paths=[project_root],
        project_root=project_root,
    ).run(exercise)
    r2 = RewindSession(
        run_dir=tmp_path / "prim-2",
        mode="run",
        strategy="pct",
        seed=77,
        include_paths=[project_root],
        project_root=project_root,
    ).run(exercise)

    assert r1.status == "pass"
    assert r2.status == "pass"
    assert r1.event_hash == r2.event_hash


@rewindpy.check(seeds=10, strategy="pct", depth=3)
def test_decorator_smoke() -> None:
    total = []
    lock = threading.Lock()

    def add(v: int) -> None:
        with lock:
            total.append(v)

    t1 = threading.Thread(target=add, args=(1,))
    t2 = threading.Thread(target=add, args=(2,))
    t1.start()
    t2.start()
    t1.join()
    t2.join()
    assert sorted(total) == [1, 2]
