"""Wave 2C tests for bytecode decoding, action bitmaps, and live crash slicing."""

from __future__ import annotations

import ast
import dis
import gc
import opcode
import py_compile
import threading
import types
import weakref
from pathlib import Path

from rewindpy import runtime
from rewindpy.bytecode_engine import (
    ACTION_DISABLE,
    ACTION_MEM_TRACE,
    ACTION_RMW_COMMIT,
    ACTION_SHARED_PREEMPT,
    CodeActionBitmap,
    build_action_bitmap,
    decode_co_code,
    decode_exception_table,
    decode_pyc_bytes,
    decode_pyc_file,
    iter_code_objects,
)
from rewindpy.crash_slicer import (
    PythonCrashSlice,
    SharedReadSite,
    slice_live_traceback,
)
from rewindpy.monitor import RewindMonitor
from rewindpy.native_bridge import (
    FLAG_WRITE,
    KIND_ATTR_WRITE,
    NativeRingBuffer,
    stable_key_hash,
)


class _MockScheduler:
    watchdog_ident = None
    live_thread_count = 1
    gc_chaos = False
    detect_races = True
    _in_turbo_prefix = False
    conflict_sites = ()
    _next_tid = 2
    _progress_counter = 0
    _sched_lock_owner_tid = None

    def __init__(self) -> None:
        self._dynamic_conflict_locs: set[str] = set()
        self._os_to_managed = {threading.get_ident(): 0}
        self.steps: list[bool] = []
        self.accesses: list[tuple[object, bool]] = []

    def is_managed_os_thread(self, ident: int) -> bool:
        return ident in self._os_to_managed

    def yield_point(self, *, op: str, loc: str, kind: str, is_rmw_commit: bool = False) -> None:
        self.steps.append(is_rmw_commit)

    def alloc_race_obj_id(self, obj: object, label: str) -> int:
        return id(obj)

    def record_mem_access(self, key: object, label: str, write: bool, loc: str, **kwargs: object) -> None:
        self.accesses.append((key, write))


def _norm_dis_instructions(code: types.CodeType) -> list[tuple[int, int, str, int | None]]:
    return [
        (ins.offset, ins.opcode, ins.opname, ins.arg)
        for ins in dis.get_instructions(code)
        if ins.opname != "EXTENDED_ARG"
    ]


def _norm_decoded_instructions(decoded: object) -> list[tuple[int, int, str, int | None]]:
    return [
        (ins.offset, ins.opcode, ins.opname, ins.arg)
        for ins in decoded
        if ins.opname != "EXTENDED_ARG"
    ]


def _sample_control_flow(items: list[int]) -> int:
    total = 0
    for item in items:
        if item < 0:
            continue
        elif item == 0:
            total += 1
        else:
            total += item
        if total > 50:
            break
    i = 0
    while i < 3:
        total += i
        i += 1
    return total


def _sample_comprehensions_and_closure(scale: int):
    squares = [x * x for x in range(scale)]
    mapping = {x: x + 1 for x in squares}
    unique = {x % 3 for x in squares}

    def inner(delta: int) -> int:
        return scale + delta + len(mapping) + len(unique)

    return inner


def _sample_try_except_finally(seq: list[str], idx: int) -> int:
    cleanup = 0
    try:
        return int(seq[idx])
    except IndexError:
        return -1
    except ValueError:
        return -2
    finally:
        cleanup += 1
        _ = cleanup


def _make_extended_arg_function() -> types.FunctionType:
    lines = ["def big_fn(flag):"]
    for i in range(275):
        lines.append(f"    v_{i} = {i + 1000}")
    lines.append("    if flag:")
    for i in range(140):
        lines.append(f"        v_0 = v_0 + {i + 2000}")
    lines.append("    return v_274 + v_0")
    ns: dict[str, object] = {}
    exec("\n".join(lines), ns)
    return ns["big_fn"]  # type: ignore[return-value]


def test_decode_co_code_parity_and_exception_table() -> None:
    """decode_co_code matches dis.get_instructions across control flow, closures, try/except, and EXTENDED_ARG."""
    closure_fn = _sample_comprehensions_and_closure(5)
    big_fn = _make_extended_arg_function()
    targets = [
        _sample_control_flow.__code__,
        _sample_comprehensions_and_closure.__code__,
        closure_fn.__code__,
        _sample_try_except_finally.__code__,
        big_fn.__code__,
    ]

    for code in targets:
        for sub_code in iter_code_objects(code):
            expected = _norm_dis_instructions(sub_code)
            actual = _norm_decoded_instructions(decode_co_code(sub_code))
            assert actual == expected, f"Mismatch in {sub_code.co_name}"

    big_decoded = decode_co_code(big_fn.__code__)
    assert any(ins.arg is not None and ins.arg >= 256 for ins in big_decoded)

    # Verify exception table decoding on try/except/finally
    try_code = _sample_try_except_finally.__code__
    exc_entries = decode_exception_table(try_code)
    assert len(exc_entries) >= 2
    for entry in exc_entries:
        assert 0 <= entry.start <= entry.end <= len(try_code.co_code)
        assert 0 <= entry.target < len(try_code.co_code)
        assert entry.depth >= 0
        assert isinstance(entry.lasti, bool)
    if hasattr(dis, "_parse_exception_table"):
        dis_entries = [
            (e.start, e.end, e.target, e.depth, e.lasti)
            for e in dis._parse_exception_table(try_code)  # type: ignore[attr-defined]
        ]
        got_entries = [
            (e.start, e.end, e.target, e.depth, e.lasti)
            for e in exc_entries
        ]
        assert got_entries == dis_entries


def test_decode_co_code_synthetic_extended_arg_and_cache_words() -> None:
    """Synthetic raw bytecode with chained EXTENDED_ARG and non-zero CACHE words decodes accurately."""
    cache_op = opcode.opmap.get("CACHE", 0)
    ext_op = opcode.opmap["EXTENDED_ARG"]
    load_const_op = opcode.opmap["LOAD_CONST"]
    load_attr_op = opcode.opmap["LOAD_ATTR"]
    ret_op = opcode.opmap["RETURN_VALUE"]

    raw = bytes(
        [
            ext_op,
            0x01,
            ext_op,
            0x02,
            load_const_op,
            0x03,
            load_attr_op,
            0x05,
            cache_op,
            0x11,
            cache_op,
            0x22,
            ret_op,
            0x00,
        ]
    )

    decoded = decode_co_code(raw)
    assert all(ins.opname != "CACHE" for ins in decoded)
    expected_ret_arg = None if ret_op < dis.HAVE_ARGUMENT else 0
    assert [(ins.offset, ins.opcode, ins.arg) for ins in decoded] == [
        (4, load_const_op, 0x010203),
        (6, load_attr_op, 5),
        (12, ret_op, expected_ret_arg),
    ]
    assert decoded[0].start_offset == 0
    assert decoded[1].cache_words == 2
    assert decoded[1].next_offset == 12


def test_pyc_roundtrip_and_iter_code_objects(tmp_path: Path) -> None:
    """decode_pyc_bytes / decode_pyc_file and iter_code_objects round-trip a compiled module."""
    src_path = tmp_path / "sample_mod.py"
    pyc_path = tmp_path / "sample_mod.pyc"
    src_path.write_text(
        (
            "def outer(a):\n"
            "    def inner(b):\n"
            "        return a + b\n"
            "    return inner\n\n"
            "class Counter:\n"
            "    def inc(self, n):\n"
            "        return n + 1\n"
        ),
        encoding="utf-8",
    )
    py_compile.compile(str(src_path), cfile=str(pyc_path), doraise=True)

    code_from_file = decode_pyc_file(pyc_path)
    code_from_bytes = decode_pyc_bytes(pyc_path.read_bytes())
    assert isinstance(code_from_file, types.CodeType)
    assert code_from_file == code_from_bytes
    assert code_from_file.co_filename.endswith("sample_mod.py")

    names = {c.co_name for c in iter_code_objects(code_from_file)}
    assert {"<module>", "outer", "inner", "Counter", "inc"}.issubset(names)


def test_action_bitmap_packing_monitor_integration_and_weakref_gc() -> None:
    """CodeActionBitmap 2-bit packing integrates with RewindMonitor and does not retain CodeType."""
    assert (ACTION_DISABLE, ACTION_MEM_TRACE, ACTION_SHARED_PREEMPT, ACTION_RMW_COMMIT) == (0, 1, 2, 3)

    def target(obj, cache):
        a = 1
        b = 2
        local_sum = a + b
        val = obj.count
        cache["k"] = val
        obj.count += 1
        return local_sum + cache["k"]

    sched = _MockScheduler()
    monitor = RewindMonitor(sched)
    code = target.__code__
    bm = monitor.get_action_bitmap(code)
    assert isinstance(bm, CodeActionBitmap)

    packed = bm.to_bytes()
    word_count = len(code.co_code) // 2
    assert len(packed) == ((word_count + 3) // 4)

    seen_actions: dict[str, set[int]] = {}
    for ins in decode_co_code(code):
        act = monitor.lookup_offset_action(code, ins.offset)
        assert act in (ACTION_DISABLE, ACTION_MEM_TRACE, ACTION_SHARED_PREEMPT, ACTION_RMW_COMMIT)
        assert bm.get(ins.offset) == act
        seen_actions.setdefault(ins.opname, set()).add(act)

    assert ACTION_DISABLE in seen_actions.get("LOAD_CONST", set())
    shared_or_mem = {ACTION_MEM_TRACE, ACTION_SHARED_PREEMPT, ACTION_RMW_COMMIT}
    assert seen_actions.get("LOAD_ATTR", set()) & shared_or_mem
    assert seen_actions.get("STORE_SUBSCR", set()) & shared_or_mem
    assert ACTION_RMW_COMMIT in seen_actions.get("STORE_ATTR", set())

    # Direct build_action_bitmap auto-classification + explicit roundtrip
    auto_bm = build_action_bitmap(code)
    assert isinstance(auto_bm, CodeActionBitmap)
    assert len(auto_bm.rmw_commit_offsets()) >= 1
    assert auto_bm.rmw_commit_offsets() <= auto_bm.shared_preempt_offsets()
    assert auto_bm.shared_preempt_offsets() <= auto_bm.mem_trace_offsets()

    # Weakref GC cleanliness: dynamic CodeType must be collectible after bitmap caching
    ns: dict[str, object] = {}
    exec("def _ephemeral(o):\n    o.x = 1\n    return o.x\n", ns)
    dyn_fn = ns["_ephemeral"]
    dyn_code = dyn_fn.__code__  # type: ignore[attr-defined]
    wr = weakref.ref(dyn_code)
    _ = monitor.get_action_bitmap(dyn_code)
    _ = monitor.lookup_offset_action(dyn_code, 0)
    del dyn_code
    del dyn_fn
    ns.clear()
    gc.collect()
    assert wr() is None


_GLOBAL_THRESHOLD = 10


def test_slice_live_traceback_shared_reads_pruned_asserts_and_ring_join(pytestconfig) -> None:
    """slice_live_traceback slices attr/subscript/global/closure reads, prunes short-circuited asserts, and joins ring writes."""
    class _State:
        def __init__(self, count: int, ready: bool) -> None:
            self.count = count
            self.ready = ready

    # 1. Full evaluation of attr, dict subscript, global, and closure cell
    state = _State(count=3, ready=True)
    cache = {"k": 4}
    closure_bias = 5

    def crash_fn() -> None:
        observed = state.count + cache["k"] + _GLOBAL_THRESHOLD + closure_bias
        assert observed == 999
        state.count = 0

    exc_obj: BaseException | None = None
    try:
        crash_fn()
    except AssertionError as exc:
        exc_obj = exc
    assert exc_obj is not None and exc_obj.__traceback__ is not None

    crash = slice_live_traceback(exc_obj)
    assert isinstance(crash, PythonCrashSlice)
    sites = crash.shared_reads
    assert all(isinstance(s, SharedReadSite) for s in sites)
    kinds_seen = {s.kind for s in sites}
    assert {"attr_read", "subscr_read", "global_read", "deref_read"}.issubset(kinds_seen)
    exprs = " ".join(s.expr for s in sites)
    assert "count" in exprs
    assert "k" in exprs
    assert "_GLOBAL_THRESHOLD" in exprs
    assert "closure_bias" in exprs

    # 2. Pytest-rewritten assertion with short-circuited conjunct
    src = (
        "def rewritten_check(obj, store):\n"
        "    assert obj.ready and store['never_read'] == 42\n"
    )
    tree = ast.parse(src, filename="<rewritten_check>", mode="exec")
    from _pytest.assertion.rewrite import rewrite_asserts

    rewrite_asserts(tree, src.encode("utf-8"), "<rewritten_check>", pytestconfig)
    compiled = compile(tree, "<rewritten_check>", "exec")
    ns: dict[str, object] = {}
    exec(compiled, ns)
    rewritten_check = ns["rewritten_check"]

    short_exc: BaseException | None = None
    try:
        rewritten_check(_State(count=0, ready=False), {"never_read": 42})  # type: ignore[operator]
    except AssertionError as exc:
        short_exc = exc
    assert short_exc is not None and short_exc.__traceback__ is not None

    short_slice = slice_live_traceback(short_exc)
    assert short_slice is not None
    assert len(short_slice.pruned_assert_vars) >= 1
    assert any(v.startswith("@py_assert") for v in short_slice.pruned_assert_vars)
    short_exprs = " ".join(s.expr for s in short_slice.shared_reads)
    assert "ready" in short_exprs
    assert "never_read" not in short_exprs

    # 3. Join SharedReadSite against NativeRingBuffer recent writes
    ring = NativeRingBuffer(prefer_native=False)
    ring.clear_ring()
    ring.record_mem_event(
        obj_id=id(state),
        key_hash=stable_key_hash("count"),
        tid=2,
        step=7,
        code_id=id(crash_fn.__code__),
        offset=12,
        kind=KIND_ATTR_WRITE,
        flags=FLAG_WRITE,
        label="state.count",
        loc="sample_crash.py:12",
    )

    joined = slice_live_traceback(exc_obj, ring_buffer=ring)
    assert joined is not None
    assert len(joined.recent_writers) >= 1
    assert joined.recent_writers[0].tid == 2
    roles = {t.role for t in joined.target_offsets}
    assert {"assert_site", "window_open", "conflict_write"}.issubset(roles)


def test_rewind_session_captures_crash_slice_metadata(tmp_path: Path) -> None:
    """RewindSession captures session.crash_slice and attaches crashSlice to result.failure.metadata."""
    shared = {"value": 0}

    with runtime.RewindSession(
        run_dir=tmp_path,
        seed=1,
        suppress_exceptions=True,
        include_paths=[Path(__file__).resolve().parent],
        detect_races=True,
    ) as session:
        def worker() -> None:
            shared["value"] = 1

        t = threading.Thread(target=worker)
        t.start()
        t.join()
        assert shared["value"] == 999

    assert session.result is not None
    assert session.result.status == "fail"
    assert session.crash_slice is not None
    assert session.result.failure is not None
    assert session.result.failure.metadata is not None
    assert "crashSlice" in session.result.failure.metadata
    payload = session.result.to_dict()
    assert "crashSlice" in payload["failure"]["metadata"]
