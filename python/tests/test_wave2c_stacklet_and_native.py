"""Wave 2C tests for native ring buffer, stacklet virtualization, fork_server, ProbeOutcome, and surgical wiring."""

from __future__ import annotations

import gc
import inspect
import io
import json
import os
import struct
import sys
import weakref
from pathlib import Path

import pytest

from rewindpy import _orig, fork_server, native_bridge, protocol, runtime
from rewindpy.bytecode_engine import (
    ACTION_DISABLE,
    ACTION_MEM_TRACE,
    ACTION_RMW_COMMIT,
    ACTION_SHARED_PREEMPT,
    build_action_bitmap,
)
from rewindpy.monitor import RewindMonitor
from rewindpy.native_bridge import (
    FLAG_WRITE,
    KIND_ATTR_READ,
    KIND_ATTR_WRITE,
    KIND_SUBSCR_WRITE,
    RING_CAPACITY,
    CodeActionTable,
    NativeRingBuffer,
    get_default_action_table,
    get_default_ring,
    get_tls_state,
    set_tls_state,
    stable_key_hash,
)
from rewindpy.protocol import (
    PROBE_FLAG_HAD_EXTERNAL_IO,
    PROBE_FLAG_HAD_UNMANAGED,
    PROBE_FLAG_HAS_DECIDING_STEP,
    PROBE_FLAG_HAS_JSON_FALLBACK,
    PROBE_FLAG_PASS_FAST,
    PROBE_FLAG_REPLAYABLE,
    PROBE_FLAG_TARGET_REACHED_KNOWN,
    PROBE_FLAG_TARGET_REACHED_VALUE,
    PROBE_FLAG_VALID_COMPLETION,
    PROBE_OUTCOME_MAGIC,
    PROBE_OUTCOME_SIZE,
    ProbeOutcome,
    WorkerResult,
    read_probe_outcome,
    read_worker_config,
    write_probe_outcome,
)
from rewindpy.stacklet import StackletPool


@pytest.mark.parametrize("prefer_native", [False, True])
def test_native_ring_buffer_and_code_action_table_roundtrip(prefer_native: bool) -> None:
    """NativeRingBuffer and CodeActionTable round-trip events, TLS state, bitmaps, and GC weakrefs."""
    ring = NativeRingBuffer() if prefer_native else NativeRingBuffer(prefer_native=False)
    table = CodeActionTable() if prefer_native else CodeActionTable(prefer_native=False)

    ring.clear_ring()
    h1 = stable_key_hash(("attr", 101, "balance"))
    h2 = stable_key_hash(("attr", 101, "balance"))
    h3 = stable_key_hash(("subscr", 202, "k"))
    assert h1 == h2
    assert h1 != h3

    ring.record_mem_event(
        obj_id=101,
        key_hash=h1,
        tid=1,
        step=5,
        code_id=0x1234,
        offset=8,
        kind=KIND_ATTR_WRITE,
        flags=FLAG_WRITE,
        label="acct.balance",
        loc="acct.py:5",
    )
    ring.record_mem_event(
        obj_id=101,
        key_hash=h1,
        tid=2,
        step=6,
        code_id=0x1234,
        offset=12,
        kind=KIND_ATTR_READ,
        flags=0,
    )
    ring.record_mem_event(
        obj_id=202,
        key_hash=h3,
        tid=3,
        step=9,
        code_id=0x5678,
        offset=16,
        kind=KIND_SUBSCR_WRITE,
        flags=FLAG_WRITE,
    )

    peeked = ring.peek_events()
    assert len(peeked) == 3

    writers = ring.recent_writers_for(101, h1)
    assert len(writers) == 1
    assert writers[0].tid == 1
    assert writers[0].step == 5

    w_seq, r_seq, cap = ring.ring_stats()
    assert w_seq - r_seq == 3
    assert cap == RING_CAPACITY

    drained = ring.drain_events()
    assert len(drained) == 3
    assert ring.peek_events() == []

    # TLS state round-trip
    set_tls_state(7, 15, 1)
    try:
        assert get_tls_state() == (7, 15, 1)
    finally:
        set_tls_state(0, 0, 0)

    # Default process-wide singletons work cleanly
    default_ring = get_default_ring()
    default_table = get_default_action_table()
    default_ring.clear_ring()
    default_ring.record_mem_event(202, h3, 4, 11, 0x9999, 4, KIND_SUBSCR_WRITE, FLAG_WRITE)
    assert len(default_ring.peek_events()) == 1
    assert len(default_ring.recent_writers_for(202, h3)) == 1
    assert len(default_ring.drain_events()) == 1

    # CodeActionTable roundtrip + WeakKeyDictionary GC cleanliness
    def sample(obj):
        x = 1
        obj.v = x
        return obj.v

    bm = build_action_bitmap(sample.__code__)
    table.set_code_bitmap(sample.__code__, bm)
    assert table.lookup_action(sample.__code__, 0) in (
        ACTION_DISABLE,
        ACTION_MEM_TRACE,
        ACTION_SHARED_PREEMPT,
        ACTION_RMW_COMMIT,
    )
    default_table.set_code_bitmap(sample.__code__, bm)
    assert default_table.lookup_action(sample.__code__, 0) in (
        ACTION_DISABLE,
        ACTION_MEM_TRACE,
        ACTION_SHARED_PREEMPT,
        ACTION_RMW_COMMIT,
    )

    ns: dict[str, object] = {}
    exec("def _ephem(o):\n    o.z = 2\n    return o.z\n", ns)
    dyn_fn = ns["_ephem"]
    dyn_code = dyn_fn.__code__  # type: ignore[attr-defined]
    wr = weakref.ref(dyn_code)
    dyn_bm = build_action_bitmap(dyn_code)
    table.set_code_bitmap(dyn_code, dyn_bm)
    _ = table.lookup_action(dyn_code, 0)
    del dyn_code
    del dyn_fn
    del dyn_bm
    ns.clear()
    gc.collect()
    assert wr() is None


def test_stacklet_pool_single_os_thread_interleaving_and_blocking_offload() -> None:
    """StackletPool interleaves generator stacklets on 1 OS thread and offloads blocking C calls."""
    trace_log: list[tuple[int, str]] = []

    def run_with_picker(picker_fn):
        steps_seen: list[int] = []
        os_counts: list[int] = []
        pool = StackletPool(force_trampoline=True)

        def task(tag: str, tid: int):
            os_counts.append(_orig.orig_active_count())
            trace_log.append((tid, f"{tag}:0"))
            yield
            os_counts.append(_orig.orig_active_count())
            trace_log.append((tid, f"{tag}:1"))
            yield
            trace_log.append((tid, f"{tag}:2"))
            return tag

        pool.spawn(1, task, "A", 1)
        pool.spawn(2, task, "B", 2)
        results = pool.run_until_complete(
            picker=picker_fn,
            on_step=lambda step, tid: steps_seen.append(step),
            reraise=True,
        )
        can_fork = pool.can_fork_mid_execution()
        pool.close()
        return steps_seen, os_counts, can_fork, results

    steps_1, counts_1, can_fork_1, res_1 = run_with_picker(lambda ready: ready[0])
    assert all(c == 1 for c in counts_1)
    assert len(steps_1) >= 4
    assert res_1 == {1: "A", 2: "B"}
    assert can_fork_1 == (os.name == "posix" and hasattr(os, "fork"))

    first_trace = list(trace_log)
    trace_log.clear()
    run_with_picker(lambda ready: ready[-1])
    assert trace_log != first_trace

    # Blocking C call offload temporarily disables mid-execution fork while OS thread runs
    pool = StackletPool(force_trampoline=True)
    observed_during_block: list[bool] = []

    def blocking_c_work() -> int:
        observed_during_block.append(pool.can_fork_mid_execution())
        return 42

    def worker_gen():
        val = pool.run_blocking_c_call(blocking_c_work)
        yield
        return val

    pool.spawn(1, worker_gen)
    results = pool.run_until_complete(reraise=True)
    assert results == {1: 42}
    assert observed_during_block == [False]
    assert pool.can_fork_mid_execution() == (os.name == "posix" and hasattr(os, "fork"))
    pool.close()


@pytest.mark.skipif(os.name != "posix" or not hasattr(os, "fork"), reason="requires POSIX os.fork")
def test_stacklet_pool_mid_execution_fork_checkpoint() -> None:
    """StackletPool.fork_checkpoint forks divergent child probes from step 2 of a multi-stacklet run."""
    pool = StackletPool(force_trampoline=True)
    child_exit_codes: list[int] = []

    def stacklet_task(label: str):
        yield
        yield
        return label

    pool.spawn(1, stacklet_task, "A")
    pool.spawn(2, stacklet_task, "B")

    forked_once = False

    def on_step(step: int, tid: int) -> None:
        nonlocal forked_once
        if step == 2 and not forked_once:
            forked_once = True
            for exit_code in (11, 22):
                res = pool.fork_checkpoint(child_fn=lambda code=exit_code: code)
                assert isinstance(res, tuple)
                _, wait_status = res
                assert os.WIFEXITED(wait_status)
                child_exit_codes.append(os.WEXITSTATUS(wait_status))

    out = pool.run_until_complete(on_step=on_step, reraise=True)
    pool.close()
    assert out == {1: "A", 2: "B"}
    assert child_exit_codes == [11, 22]


def test_fork_server_parent_death_watcher_gc_freeze_and_fork_at_step(tmp_path: Path, monkeypatch) -> None:
    """fork_server uses zero-thread _ParentDeathWatcher, gc.freeze(), and handles fork_at_step RPC."""
    watcher_cls = getattr(fork_server, "_ParentDeathWatcher")
    sig = inspect.signature(watcher_cls)
    if "parent_pids" in sig.parameters:
        watcher = watcher_cls(parent_pids=(os.getppid(),))
    else:
        watcher = watcher_cls((os.getppid(),))
    try:
        expected_backend = (
            "kqueue"
            if sys.platform == "darwin"
            else ("pidfd" if sys.platform.startswith("linux") else None)
        )
        if expected_backend is not None:
            assert watcher.backend == expected_backend
        assert not fork_server._has_background_threads()
    finally:
        if hasattr(watcher, "close"):
            watcher.close()

    # Verify gc.freeze / gc.unfreeze invocation during serve(allow_fork=True)
    freeze_calls: list[str] = []
    if hasattr(gc, "freeze"):
        orig_freeze = gc.freeze
        orig_unfreeze = getattr(gc, "unfreeze", None)
        monkeypatch.setattr(gc, "freeze", lambda: (freeze_calls.append("freeze"), orig_freeze()))
        if orig_unfreeze is not None:
            monkeypatch.setattr(gc, "unfreeze", lambda: (freeze_calls.append("unfreeze"), orig_unfreeze()))
        out = io.StringIO()
        assert (
            fork_server.serve(
                stdin=io.StringIO('{"op":"ping"}\n{"op":"shutdown"}\n'),
                stdout=out,
                allow_fork=True,
            )
            == 0
        )
        assert "freeze" in freeze_calls
        assert not fork_server._has_background_threads()

    if os.name == "posix" and hasattr(os, "fork"):
        target_script = tmp_path / "target_mod.py"
        target_script.write_text(
            "def test_ok():\n    x = 1 + 1\n    assert x == 2\n",
            encoding="utf-8",
        )
        slot_file = tmp_path / "probe_slots.bin"

        reqs = []
        for idx, ckpt in enumerate((0, 2)):
            run_dir = tmp_path / f"run_{idx}"
            run_dir.mkdir()
            cfg_path = run_dir / ".worker_config.json"
            cfg_path.write_text(
                json.dumps(
                    {
                        "runId": f"r-{idx}",
                        "runDir": str(run_dir),
                        "mode": "check",
                        "strategy": "pct",
                        "seed": idx + 1,
                        "target": f"{target_script}::test_ok",
                        "targetKind": "pytest",
                        "projectRoot": str(tmp_path),
                    }
                ),
                encoding="utf-8",
            )
            reqs.append(
                json.dumps(
                    {
                        "op": "fork_at_step",
                        "configPath": str(cfg_path),
                        "checkpointStep": ckpt,
                        "probeOutcomePath": str(slot_file),
                        "probeOutcomeSlot": idx,
                        "slotIndex": idx,
                    }
                )
            )
        reqs.append(json.dumps({"op": "shutdown"}))
        rpc_out = io.StringIO()
        rc = fork_server.serve(
            stdin=io.StringIO("\n".join(reqs) + "\n"),
            stdout=rpc_out,
            project_root=tmp_path,
            allow_fork=True,
        )
        assert rc == 0
        responses = [json.loads(line) for line in rpc_out.getvalue().splitlines() if line.strip()]
        assert len(responses) == 3
        assert responses[0]["ok"] is True
        assert responses[1]["ok"] is True
        assert slot_file.is_file()
        po0 = read_probe_outcome(slot_file, slot_index=0)
        po1 = read_probe_outcome(slot_file, slot_index=1)
        assert po0.status == "pass"
        assert po1.status == "pass"


def test_probe_outcome_binary_layout_and_mmap_slots(tmp_path: Path) -> None:
    """96-byte ProbeOutcome binary packing matches Rust layout byte-for-byte and supports mmap multi-slots."""
    assert PROBE_OUTCOME_MAGIC == b"RWPO0001"
    assert PROBE_OUTCOME_SIZE == 96

    digest = bytes((i * 7 + 3) & 0xFF for i in range(32))
    flags = (
        PROBE_FLAG_REPLAYABLE
        | PROBE_FLAG_HAD_UNMANAGED
        | PROBE_FLAG_TARGET_REACHED_KNOWN
        | PROBE_FLAG_TARGET_REACHED_VALUE
        | PROBE_FLAG_VALID_COMPLETION
        | PROBE_FLAG_PASS_FAST
        | PROBE_FLAG_HAS_JSON_FALLBACK
        | PROBE_FLAG_HAD_EXTERNAL_IO
    )
    outcome = ProbeOutcome(
        status="fail",
        exit_code=-11,
        steps=0x0102030405060708,
        virtual_time_ns=987_654_321_012,
        event_count=42_000,
        flags=flags,
        event_hash_bytes=digest,
        deciding_step=-1,
        seed=0x123456789ABCDEF0,
    )
    packed = outcome.pack()
    assert len(packed) == 96
    assert packed[0:8] == b"RWPO0001"
    assert struct.unpack("<I", packed[8:12])[0] == 1
    assert struct.unpack("<i", packed[12:16])[0] == -11
    assert struct.unpack("<Q", packed[16:24])[0] == 0x0102030405060708
    assert struct.unpack("<Q", packed[24:32])[0] == 987_654_321_012
    assert struct.unpack("<Q", packed[32:40])[0] == 42_000
    assert struct.unpack("<Q", packed[40:48])[0] == flags
    assert packed[48:80] == digest
    assert struct.unpack("<Q", packed[80:88])[0] == 0xFFFFFFFFFFFFFFFF
    assert struct.unpack("<Q", packed[88:96])[0] == 0x123456789ABCDEF0

    unpacked = ProbeOutcome.unpack(packed)
    assert unpacked == outcome

    deciding_outcome = ProbeOutcome(
        status="deadlock",
        exit_code=2,
        steps=77,
        virtual_time_ns=500,
        event_count=12,
        flags=PROBE_FLAG_REPLAYABLE,
        event_hash_bytes=digest,
        deciding_step=55,
        seed=99,
    )
    deciding_packed = deciding_outcome.pack()
    assert struct.unpack("<I", deciding_packed[8:12])[0] == 3
    assert struct.unpack("<Q", deciding_packed[40:48])[0] == (
        PROBE_FLAG_REPLAYABLE | PROBE_FLAG_HAS_DECIDING_STEP
    )
    assert struct.unpack("<Q", deciding_packed[80:88])[0] == 55
    assert struct.unpack("<Q", deciding_packed[88:96])[0] == 99
    deciding_unpacked = ProbeOutcome.unpack(deciding_packed)
    assert deciding_unpacked.status == "deadlock"
    assert deciding_unpacked.deciding_step == 55
    assert deciding_unpacked.seed == 99
    assert deciding_unpacked.flags & PROBE_FLAG_HAS_DECIDING_STEP

    # Multi-slot mmap write/read roundtrip
    slot_path = tmp_path / ".probe_outcome.bin"
    statuses = ("pass", "fail", "timeout", "deadlock", "divergence", "unmanaged_error", "harness_error", "error")
    for idx, st in enumerate(statuses):
        wr = WorkerResult(
            status=st,
            exit_code=0 if st == "pass" else idx + 1,
            steps=100 + idx,
            virtual_time_ns=1000 * (idx + 1),
            event_count=10 + idx,
            event_hash="sha256:" + f"{idx:02x}" * 32,
            had_unmanaged=(idx % 2 == 1),
            replayable=(idx % 3 != 0),
            target_reached=(idx % 2 == 0),
            valid_completion=(st == "pass"),
            had_external_io=(idx % 2 == 0),
        )
        po = ProbeOutcome.from_worker_result(
            wr,
            deciding_step=(idx * 5 if idx else -1),
            has_json_fallback=(st != "pass"),
            seed=1000 + idx,
            pass_fast=(st == "pass"),
        )
        write_probe_outcome(slot_path, po, slot_index=idx)

    for idx, st in enumerate(statuses):
        got = read_probe_outcome(slot_path, slot_index=idx)
        assert got.status == st
        assert got.steps == 100 + idx
        assert got.deciding_step == (idx * 5 if idx else -1)
        assert got.seed == 1000 + idx
        assert bool(got.flags & PROBE_FLAG_PASS_FAST) == (st == "pass")
        assert bool(got.flags & PROBE_FLAG_HAS_DECIDING_STEP) == (idx > 0)
        converted = got.to_worker_result()
        assert converted.status == st
        assert converted.event_hash == "sha256:" + f"{idx:02x}" * 32
        assert converted.had_unmanaged == (idx % 2 == 1)
        assert converted.replayable == (idx % 3 != 0)
        assert converted.target_reached == (idx % 2 == 0)
        assert converted.valid_completion == (st == "pass")
        assert converted.had_external_io == (idx % 2 == 0)


def test_surgical_strategy_and_target_bci_set_wiring(tmp_path: Path) -> None:
    """surgical strategy and target_bci_set wire through WorkerConfig, RewindSession, RewindScheduler, and RewindMonitor."""
    cfg_path = tmp_path / ".worker_config.json"
    cfg_path.write_text(
        json.dumps(
            {
                "runId": "surg-1",
                "runDir": str(tmp_path),
                "mode": "check",
                "strategy": "surgical",
                "target": "sample.py::test_x",
                "targetBciSet": ["sample.py:12@4", "sample.py:18@10"],
            }
        ),
        encoding="utf-8",
    )
    cfg = read_worker_config(cfg_path)
    assert cfg.strategy == "surgical"
    assert list(cfg.target_bci_set) == ["sample.py:12@4", "sample.py:18@10"]

    target_specs = [f"{Path(__file__).name}:1@0", "sample.py:18@10"]
    with runtime.RewindSession(
        run_dir=tmp_path / "session",
        strategy="surgical",
        target_bci_set=target_specs,
        seed=1,
        include_paths=[Path(__file__).resolve().parent],
    ) as session:
        assert session.scheduler.strategy == "surgical"
        assert list(session.scheduler.target_bci_set) == target_specs
        assert isinstance(session.monitor, RewindMonitor)
        assert list(session.monitor._target_bci_set) == target_specs

    assert session.result is not None
    assert session.result.status == "pass"
