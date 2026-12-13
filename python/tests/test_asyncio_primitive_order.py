"""asyncio primitives and concurrent.futures callbacks keep CPython's wake/callback order (F-PY-12).

Differential: every workload runs under plain CPython and under a RewindSession (seeds 0..19, strategies
pct and wakeup). Default mode must reproduce CPython exactly; the old seeded permutation is reachable
only through ``fault_inject=["asyncio-order-chaos"]``.

Each asyncio workload records two things: the user-visible outcome, and the primitive-level trace (the
order in which the primitive resolved its waiter futures, expressed as positions in the waiter deque).
The waiters announce arrival without spinning, so the workloads cannot be starved by a ready-queue
policy, and the primitive-level trace does not depend on the ready-queue order at all.
"""

import asyncio
import concurrent.futures as cf
import json
import threading

import pytest

from rewindpy import _orig, patch, runtime
from rewindpy.patch import get_active_scheduler

N = 4
SEEDS = range(20)
STRATEGIES = ("pct", "wakeup")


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


def session(path, **options):
    return runtime.RewindSession(run_dir=path, suppress_exceptions=False, include_paths=[path], **options)


class _Recorder:
    """Tags waiter futures with the creating task's name and logs set_result calls per primitive."""

    def __init__(self):
        self.wakes = []
        self.watched = {}
        self.owner = {}  # id(waiter future) -> (primitive name, future); futures kept alive here
        self.labels = {}

    def install(self):
        loop = asyncio.get_running_loop()
        rec = self

        class RecFuture(asyncio.Future):
            def set_result(self, result):
                entry = rec.owner.get(id(self))
                if entry is not None and entry[1] is self:
                    rec.wakes.append((entry[0], self.tag))
                return super().set_result(result)

        def create_future():
            fut = RecFuture(loop=loop)
            task = asyncio.current_task()
            fut.tag = task.get_name() if task is not None else "?"
            return fut

        loop.create_future = create_future

    def watch(self, name, get_deque):
        self.watched[name] = get_deque

    def snapshot(self, name):
        """Waiter-deque order once every waiter has arrived; registers those futures for wake logging."""
        waiters = list(self.watched[name]() or ())
        for w in waiters:
            self.owner[id(w)] = (name, w)
        return [w.tag for w in waiters]

    def spawn(self, coro_fn, n=N):
        """Start n named tasks; the returned future resolves once the last one is about to block."""
        loop = asyncio.get_running_loop()
        all_in = loop.create_future()
        arrived = [0]

        def arrive():
            arrived[0] += 1
            if arrived[0] == n:
                all_in.set_result(None)

        tasks = [asyncio.create_task(coro_fn(i, arrive), name=f"w{i}") for i in range(n)]
        sched = get_active_scheduler()
        if sched is not None:
            for t in tasks:
                self.labels[sched.get_asyncio_task_label(t)] = t.get_name()
        return tasks, all_in

    def ranks(self, name, queue_order):
        return [queue_order.index(tag) for prim, tag in self.wakes if prim == name and tag in queue_order]


def w_lock():
    async def main():
        rec = _Recorder()
        rec.install()
        lock = asyncio.Lock()
        rec.watch("lock", lambda: lock._waiters)
        order = []
        await lock.acquire()

        async def waiter(i, arrive):
            arrive()
            try:
                async with lock:
                    order.append(f"w{i}")
                    await asyncio.sleep(0)
            except asyncio.CancelledError:
                order.append(f"cancelled-w{i}")

        tasks, all_in = rec.spawn(waiter)
        await all_in
        queue_order = rec.snapshot("lock")
        head = next(t for t in tasks if t.get_name() == queue_order[0])
        head.cancel()  # cancel the head waiter before the release
        lock.release()
        await asyncio.gather(*tasks)
        return {"order": order, "queue": queue_order}, rec.ranks("lock", queue_order), rec

    return asyncio.run(main())


def w_sem():
    async def main():
        rec = _Recorder()
        rec.install()
        sem = asyncio.Semaphore(1)
        rec.watch("sem", lambda: sem._waiters)
        order = []
        await sem.acquire()

        async def waiter(i, arrive):
            arrive()
            async with sem:
                order.append(f"w{i}")
                await asyncio.sleep(0)

        tasks, all_in = rec.spawn(waiter)
        await all_in
        queue_order = rec.snapshot("sem")
        sem.release()
        await asyncio.gather(*tasks)
        return {"order": order, "queue": queue_order}, rec.ranks("sem", queue_order), rec

    return asyncio.run(main())


def w_queue():
    async def main():
        rec = _Recorder()
        rec.install()
        q = asyncio.Queue(maxsize=1)
        rec.watch("getters", lambda: q._getters)
        rec.watch("putters", lambda: q._putters)
        got = []

        async def getter(i, arrive):
            arrive()
            got.append((f"w{i}", await q.get()))

        gtasks, all_in = rec.spawn(getter)
        await all_in
        get_order = rec.snapshot("getters")
        for v in range(N):
            await q.put(v)
        await asyncio.gather(*gtasks)

        q.put_nowait("x")  # bounded queue is now full: putters block

        async def putter(i, arrive):
            arrive()
            await q.put(f"w{i}")

        ptasks, all_in = rec.spawn(putter)
        await all_in
        put_order = rec.snapshot("putters")
        drained = [await q.get() for _ in range(N + 1)]
        await asyncio.gather(*ptasks)
        trace = (rec.ranks("getters", get_order), rec.ranks("putters", put_order))
        return {"got": got, "drained": drained, "get_queue": get_order, "put_queue": put_order}, trace, rec

    return asyncio.run(main())


def w_event():
    async def main():
        rec = _Recorder()
        rec.install()
        ev = asyncio.Event()
        rec.watch("event", lambda: ev._waiters)
        order = []

        async def waiter(i, arrive):
            arrive()
            await ev.wait()
            order.append(f"w{i}")

        tasks, all_in = rec.spawn(waiter)
        await all_in
        queue_order = rec.snapshot("event")
        ev.set()
        await asyncio.gather(*tasks)
        return {"order": order, "queue": queue_order}, rec.ranks("event", queue_order), rec

    return asyncio.run(main())


def w_cond():
    async def main():
        rec = _Recorder()
        rec.install()
        cond = asyncio.Condition()
        rec.watch("cond", lambda: cond._waiters)
        order = []

        async def waiter(i, arrive):
            async with cond:
                arrive()
                await cond.wait()
                order.append(f"w{i}")

        tasks, all_in = rec.spawn(waiter)
        await all_in
        queue_order = rec.snapshot("cond")
        async with cond:
            cond.notify(1)
        async with cond:
            cond.notify_all()
        await asyncio.gather(*tasks)
        return {"order": order, "queue": queue_order}, rec.ranks("cond", queue_order), rec

    return asyncio.run(main())


def w_futures():
    fut = cf.Future()
    state = {}
    order = []

    def first(f):
        state["value"] = f.result()
        order.append("first")

    def second(f):
        order.append(("second-saw", state.get("value")))

    fut.add_done_callback(first)
    fut.add_done_callback(second)
    for i in range(3):
        fut.add_done_callback(lambda f, i=i: order.append(i))
    fut.set_result(7)
    return {"order": order}, list(order), None


WORKLOADS = {"lock": w_lock, "sem": w_sem, "queue": w_queue, "event": w_event, "cond": w_cond, "futures": w_futures}


def _under_rewind(tmp_path, fn, seed, strategy, chaos):
    box = {}
    kw = {"fault_inject": ["asyncio-order-chaos"]} if chaos else {}
    run_dir = tmp_path / f"{fn.__name__}-{strategy}-{seed}-{int(chaos)}"
    res = session(run_dir, seed=seed, strategy=strategy, **kw).run(lambda: box.update(out=fn()))
    assert res.status == "pass", (seed, strategy, res.failure)
    return box["out"], res, run_dir


@pytest.mark.parametrize("name", list(WORKLOADS))
@pytest.mark.parametrize("strategy", STRATEGIES)
def test_default_mode_matches_cpython(tmp_path, name, strategy):
    fn = WORKLOADS[name]
    ref_outcome, ref_trace, _ = fn()
    for seed in SEEDS:
        (outcome, trace, _), _res, _dir = _under_rewind(tmp_path, fn, seed, strategy, chaos=False)
        assert trace == ref_trace, f"{name} seed={seed}: primitive wake order differs from CPython"
        assert outcome == ref_outcome, f"{name} seed={seed}: outcome differs from CPython"


@pytest.mark.parametrize("name", list(WORKLOADS))
def test_order_chaos_is_opt_in(tmp_path, name):
    with session(tmp_path / "probe", fault_inject=["asyncio-order-chaos"]) as run:
        landed = getattr(run.scheduler, "asyncio_order_chaos", None) is True
    if not landed:
        pytest.skip("scheduler has no asyncio_order_chaos attribute (fault mode asyncio-order-chaos not landed)")
    fn = WORKLOADS[name]
    _, ref_trace, _ = fn()
    traces = set()
    for strategy in STRATEGIES:
        for seed in SEEDS:
            (_, trace, _), _res, _dir = _under_rewind(tmp_path, fn, seed, strategy, chaos=True)
            traces.add(repr(trace))
    assert traces - {repr(ref_trace)}, f"{name}: asyncio-order-chaos never perturbed the wake order"


def _read_events(run_dir):
    lines = (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
    return [json.loads(line) for line in lines if line.strip()]


@pytest.mark.parametrize("name,op", [("lock", "asyncio.lock_wakeup"), ("sem", "asyncio.sem_wakeup"),
                                     ("event", "asyncio.event_set"), ("cond", "asyncio.cond_notify")])
def test_wake_events_name_the_woken_waiter_and_replay(tmp_path, name, op):
    fn = WORKLOADS[name]
    (outcome, _, rec), res, run_dir = _under_rewind(tmp_path, fn, 3, "pct", chaos=False)
    woken = []
    for ev in _read_events(run_dir):
        if ev.get("op") == op:
            detail = ev.get("detail", "")
            assert detail.startswith("woke="), detail
            woken += [rec.labels.get(label, label) for label in detail[len("woke="):].split(",") if label]
    expected = [tag for prim, tag in rec.wakes if prim == name and tag.startswith("w")]
    assert woken == expected
    again = tmp_path / "again"
    (outcome2, _, _), res2, _ = _under_rewind(again, fn, 3, "pct", chaos=False)
    assert outcome2 == outcome
    assert res2.event_hash == res.event_hash


def test_futures_callback_event_kept(tmp_path):
    (_, _, _), _res, run_dir = _under_rewind(tmp_path, w_futures, 0, "pct", chaos=False)
    assert any(ev.get("op") == "futures.callbacks" for ev in _read_events(run_dir))


def test_condition_notify_install_uninstall_restores_members(tmp_path):
    had_private = hasattr(asyncio.Condition, "_notify")
    public = asyncio.Condition.__dict__["notify"]
    patch.install_patches()
    try:
        assert hasattr(asyncio.Condition, "_notify") == had_private
        assert _orig.orig_asyncio_Condition_notify_attr == ("_notify" if had_private else "notify")
        with session(tmp_path):

            async def main():
                cond = asyncio.Condition()
                with pytest.raises(RuntimeError):
                    cond.notify()  # the public lock check survives patching on every version
                async with cond:
                    cond.notify()

            asyncio.run(main())
    finally:
        patch.uninstall_patches()
    assert hasattr(asyncio.Condition, "_notify") == had_private
    assert asyncio.Condition.__dict__["notify"] is public


def test_two_loops_in_two_threads_keep_their_own_task_counts(tmp_path):
    seen = {}

    def body():
        sched = get_active_scheduler()
        a_started = threading.Event()
        b_done = threading.Event()

        def run_a():
            async def main():
                blockers = [asyncio.create_task(asyncio.sleep(3600)) for _ in range(3)]
                await asyncio.sleep(0)
                a_started.set()
                b_done.wait()  # loop A is parked with 4 live tasks while loop B runs and closes
                seen["a_live_after_b"] = sched._active_asyncio_tasks
                for t in blockers:
                    t.cancel()
                await asyncio.gather(*blockers, return_exceptions=True)

            asyncio.run(main())

        def run_b():
            a_started.wait()

            async def small():
                await asyncio.gather(asyncio.sleep(0), asyncio.sleep(0))

            asyncio.run(small())
            seen["after_b_closed"] = sched._active_asyncio_tasks
            b_done.set()

        threads = [threading.Thread(target=run_a), threading.Thread(target=run_b)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        seen["end"] = sched._active_asyncio_tasks

    res = session(tmp_path, seed=1).run(body)
    assert res.status == "pass", res.failure
    assert seen["after_b_closed"] >= 4, seen
    assert seen["a_live_after_b"] >= 4, seen
    assert seen["end"] == 0, seen
