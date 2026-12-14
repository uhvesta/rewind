import ast
import dis
import gc
import sys
import threading
import types
import weakref

import pytest

from rewindpy.monitor import RewindMonitor, _INTERNAL_OS_IDENTS


class Scheduler:
    watchdog_ident = None
    live_thread_count = 1
    gc_chaos = detect_races = _in_turbo_prefix = False
    conflict_sites = ()
    _next_tid = 2
    _progress_counter = 0
    _sched_lock_owner_tid = None

    def __init__(self):
        self._dynamic_conflict_locs = set()
        self._os_to_managed = {threading.get_ident(): 0}
        self.steps = []
        self.accesses = []

    def is_managed_os_thread(self, ident):
        return ident in self._os_to_managed

    def yield_point(self, *, op, loc, kind, is_rmw_commit=False):
        self.steps.append(is_rmw_commit)

    def alloc_race_obj_id(self, obj, label):
        return id(obj)

    def record_mem_access(self, key, label, write, loc):
        self.accesses.append((key, write))


def offsets(code, *names):
    return {i.offset for i in dis.get_instructions(code) if i.opname in names}


def sample(d):
    return d["x"]


@pytest.mark.parametrize("watchdog", [True, False])
def test_internal(watchdog):
    m = RewindMonitor(Scheduler())
    ident = threading.get_ident()
    if watchdog:
        m.scheduler.watchdog_ident = ident
    else:
        _INTERNAL_OS_IDENTS.add(ident)
    try:
        for callback in (m._on_line, m._on_instruction, m._on_py_start, m._on_py_resume):
            assert callback(sample.__code__, 0) is None
    finally:
        if not watchdog:
            _INTERNAL_OS_IDENTS.discard(ident)


def test_dynamic(monkeypatch):
    calls = []
    m = RewindMonitor(Scheduler())
    m._tool_id = 4
    monkeypatch.setattr(sys, "monitoring", types.SimpleNamespace(
        restart_events=lambda: calls.append(True)), raising=False)
    m.scheduler._dynamic_conflict_locs.add("a")
    m.on_dynamic_conflict_loc_added("a")
    assert m._matches_conflict_site("a")
    assert len(calls) == 1
    m.scheduler._dynamic_conflict_locs.add("b")
    m._on_instruction(sample.__code__, 0)
    assert len(calls) == 2


def test_local_and_inplace():
    def f(a, b, c):
        a += [1]
        b |= {2}
        c |= {"x": 1}
        x, y = a
        return [i for i in a], {i for i in a}, {i: i for i in a}

    code = f.__code__
    pure, _ = RewindMonitor._analyze_code_pure_local(code)
    inplace = offsets(code, "BINARY_OP", "INPLACE_ADD", "INPLACE_OR")
    assert len(inplace) == 3
    assert not pure.intersection(inplace | offsets(code, "UNPACK_SEQUENCE"))
    assert inplace <= RewindMonitor._analyze_code_shared_ops(code)
    mem = RewindMonitor._analyze_code_mem_ops(code)
    assert all(mem[o][0] == "container_write" for o in inplace)
    if sys.version_info >= (3, 12):
        builders = offsets(code, "LIST_APPEND", "SET_ADD", "MAP_ADD")
        assert len(builders) == 3
        assert builders <= pure


def test_shared():
    def f(d):
        for k in d:
            yield k
        for i in range(10):
            yield i
        d[:] = d[1:]
        return [*d], {**d}, {*d}

    code = f.__code__
    shared = RewindMonitor._analyze_code_shared_ops(code)
    first, second = sorted(offsets(code, "FOR_ITER"))
    assert first in shared and second not in shared
    writes = offsets(code, "STORE_SLICE", "LIST_EXTEND", "DICT_UPDATE", "SET_UPDATE")
    reads = offsets(code, "BINARY_SLICE")
    assert writes | reads | offsets(code, "YIELD_VALUE") <= shared
    mem = RewindMonitor._analyze_code_mem_ops(code)
    assert all(mem[o][0] == "container_write" for o in writes)
    assert all(mem[o][0] == "container_read" for o in reads)


def siblings():
    n = 0

    def read():
        return n

    def write():
        nonlocal n
        n += 1

    return read, write


def test_cells():
    m = RewindMonitor(Scheduler())
    m.scheduler.detect_races = True
    m.scheduler.live_thread_count = 2
    reader, writer = siblings()
    for fn, op in [(reader, "LOAD_DEREF"), (writer, "STORE_DEREF")]:
        code = fn.__code__
        offset, = offsets(code, op)
        assert offset in m._code_shared_ops_for(code)
        m._handle_race_instruction(code, offset, sys._getframe())
    (a, read), (b, write) = m.scheduler.accesses
    assert a == b and not read and write
    m._code_shared_ops_for(siblings.__code__)
    assert "n" in m._closure_mutated_cells[reader.__code__]


def test_pytest_formatting():
    from _pytest.assertion.rewrite import rewrite_asserts

    source = b"def f(x): assert x.value"
    tree = ast.parse(source)
    rewrite_asserts(tree, source)
    code = next(c for c in compile(tree, "test.py", "exec").co_consts
                if isinstance(c, types.CodeType))
    assert RewindMonitor._analyze_code_shared_ops(code) == {
        i.offset for i in dis.get_instructions(code) if i.argval == "value"
    }


def test_weak():
    m = RewindMonitor(Scheduler())
    code = compile("x += 1", "temporary.py", "exec")
    ref = weakref.ref(code)
    m._on_py_start(code, 0)
    m._format_offset_loc(code, 0)
    m._format_line_loc(code, 1)
    m._code_mem_ops_for(code)
    m._code_pure_local_for(code)
    m._code_rmw_commits_for(code)
    del code
    gc.collect()
    assert ref() is None


@pytest.mark.skipif(not hasattr(sys, "monitoring"), reason="PEP 669")
def test_epoch():
    api = sys.monitoring
    m = RewindMonitor(Scheduler(), include_paths=[__file__])
    m.start()
    try:
        tid = m._tool_id
        assert api.get_events(tid) == api.events.PY_START | api.events.PY_RESUME | api.events.PY_THROW
        sample({"x": 1})
        assert sample.__code__ in m._tracked_user_codes
        assert api.get_local_events(tid, sample.__code__) == 0
        m.scheduler.live_thread_count = 2
        m.on_concurrency_epoch_changed(True)
        for code in (sample.__code__, sys._getframe().f_code):
            assert api.get_local_events(tid, code) & api.events.INSTRUCTION
        assert api.get_local_events(tid, dis.dis.__code__) == 0
        sample({"x": 2})
        m.scheduler.live_thread_count = 1
        m.on_concurrency_epoch_changed(False)
        assert api.get_local_events(tid, sample.__code__) == 0
        assert m.scheduler.steps
    finally:
        m.stop()


def test_commits():
    def update(c, d, k, v):
        global global_x
        c.n += 1
        tmp = c.n
        c.n = tmp + 1
        d[k] += 1
        global_x += 1
        if k not in d:
            d[k] = v
        d["count"] = d["count"] + 1

    m = RewindMonitor(Scheduler())
    m.scheduler.live_thread_count = 2
    for code in (update.__code__, siblings()[1].__code__):
        stores = offsets(code, "STORE_ATTR", "STORE_SUBSCR", "STORE_GLOBAL", "STORE_DEREF")
        assert m._code_rmw_commits_for(code) == stores
        assert stores <= m._code_shared_ops_for(code)
        for offset in stores:
            m._on_instruction(code, offset)
            assert m.scheduler.steps.pop() is True
            m._use_settrace = True
            frame = types.SimpleNamespace(f_code=code, f_lasti=offset, f_lineno=1)
            m._trace_local(frame, "opcode", None)
            assert m.scheduler.steps.pop() is True


def test_async_and_legacy_scheduler():
    class Legacy(Scheduler):
        _active_asyncio_tasks = 2

        def yield_point(self, *, op, loc, kind):
            self.steps.append(op)

    async def update(c, ready):
        await ready
        c.n += 1

    m = RewindMonitor(Legacy())
    assert not m._concurrent_epoch
    code = update.__code__
    assert offsets(code, "SEND", "YIELD_VALUE") <= m._code_shared_ops_for(code)
    store, = offsets(code, "STORE_ATTR")
    m._on_instruction(code, store)
    assert m.scheduler.steps == []
    m.scheduler.live_thread_count = 2
    m._on_instruction(code, store)
    assert m.scheduler.steps == ["shared_op"]


def test_names_and_merge():
    code = compile("x = f(**d)\ndel x", "module.py", "exec")
    mem = RewindMonitor._analyze_code_mem_ops(code)
    shared = RewindMonitor._analyze_code_shared_ops(code)
    for op, kind in (
        ("LOAD_NAME", "global_read"),
        ("STORE_NAME", "global_write"),
        ("DELETE_NAME", "global_write"),
        ("DICT_MERGE", "container_write"),
    ):
        sites = offsets(code, op)
        assert sites and sites <= shared
        assert all(mem[o][0] == kind for o in sites)
