"""asyncio event-loop fidelity under rewindpy (F-PY-01 / F-PY-02, audit A3:A01..A05).

Default mode must keep CPython's documented loop semantics: the ready batch present
at the start of a turn runs FIFO and completely, timers with distinct deadlines fire in
deadline order, and a zero-cost spinning callback cannot starve timers or timed thread
waits. The legacy random ready-index exploration is opt-in via
``fault_inject=["asyncio-order-chaos"]``.
"""

import asyncio
import json
import queue
import threading

import pytest

from rewindpy import patch, runtime, scheduler

STRATEGIES = ("pct", "wakeup", "random")
SEEDS = range(4)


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


def run_rewind(path, program, **options):
    box = []
    with session(path, **options) as run:
        box.append(program())
    return box[0], run.result


def assert_differential(tmp_path, program, *, seeds=SEEDS, strategies=STRATEGIES, **options):
    """`program` observes the same trace under plain CPython and under every seed/strategy."""
    assert scheduler.get_active_scheduler() is None
    expected = program()
    for strategy in strategies:
        for seed in seeds:
            got, result = run_rewind(tmp_path / f"{strategy}-{seed}", program, strategy=strategy, seed=seed, **options)
            assert got == expected, (strategy, seed)
            assert result.status == "pass", (strategy, seed, result.failure)
    return expected


def with_loop(body):
    loop = asyncio.new_event_loop()
    try:
        return body(loop)
    finally:
        loop.close()


# ---------------------------------------------------------------- ready queue (A01/A02)


def prog_call_soon_batch():
    def body(loop):
        out = []

        def c():
            out.append("C")
            loop.call_soon(out.append, "nested")

        loop.call_soon(out.append, "A")
        loop.call_soon(out.append, "B")
        loop.call_soon(c)
        loop.call_soon(out.append, "D")
        loop._run_once()
        out.append(("ready", len(loop._ready)))
        loop._run_once()
        return out

    return with_loop(body)


def test_call_soon_fifo_batch_and_nested_registration(tmp_path):
    expected = assert_differential(tmp_path, prog_call_soon_batch)
    assert expected == ["A", "B", "C", "D", ("ready", 1), "nested"]


def prog_stop_from_first_callback():
    def body(loop):
        out = []

        def first():
            out.append("A")
            loop.stop()

        loop.call_soon(first)
        loop.call_soon(out.append, "B")
        loop.call_soon(out.append, "C")
        loop.run_forever()
        out.append("stopped")
        loop.call_soon(out.append, "D")
        loop.call_soon(loop.stop)
        loop.run_forever()
        return out

    return with_loop(body)


def test_stop_from_first_callback_runs_siblings(tmp_path):
    expected = assert_differential(tmp_path, prog_stop_from_first_callback)
    assert expected == ["A", "B", "C", "stopped", "D"]


def prog_cancelled_handles():
    def body(loop):
        out = []
        loop.call_soon(out.append, "A")
        hx = loop.call_soon(out.append, "X")
        handles = {}
        loop.call_soon(lambda: handles["y"].cancel())
        handles["y"] = loop.call_soon(out.append, "Y")
        loop.call_soon(out.append, "B")
        hx.cancel()
        loop.call_soon(loop.stop)
        loop.run_forever()
        return out

    return with_loop(body)


def test_cancelled_handle_in_batch(tmp_path):
    expected = assert_differential(tmp_path, prog_cancelled_handles)
    assert expected == ["A", "B"]


def prog_call_soon_threadsafe():
    async def main():
        loop = asyncio.get_running_loop()
        out = []
        loop.call_soon(out.append, 1)
        loop.call_soon_threadsafe(out.append, 2)
        loop.call_soon(out.append, 3)
        loop.call_soon_threadsafe(out.append, 4)
        await asyncio.sleep(0)
        await asyncio.sleep(0)
        return out

    return asyncio.run(main())


def test_call_soon_threadsafe_from_loop_thread(tmp_path):
    assert assert_differential(tmp_path, prog_call_soon_threadsafe) == [1, 2, 3, 4]


# ---------------------------------------------------------------- tasks


def prog_tasks_sleep0():
    async def main():
        out = []

        async def worker(i):
            for k in range(3):
                out.append((i, k))
                await asyncio.sleep(0)
            return i

        tasks = [asyncio.create_task(worker(i)) for i in range(4)]
        res = await asyncio.gather(*tasks, worker(9))
        out.append(tuple(res))
        return out

    return asyncio.run(main())


def test_tasks_round_robin_and_gather(tmp_path):
    expected = assert_differential(tmp_path, prog_tasks_sleep0)
    assert expected[:4] == [(0, 0), (1, 0), (2, 0), (3, 0)]


def prog_cancel_with_completion_queued():
    async def main():
        loop = asyncio.get_running_loop()
        out = []
        fut = loop.create_future()

        async def waiter(name, f):
            try:
                v = await f
                out.append((name, "woke", v))
                await asyncio.sleep(0)
                out.append((name, "after"))
            except asyncio.CancelledError:
                out.append((name, "cancelled"))
                raise

        t1 = asyncio.create_task(waiter("t1", fut))
        await asyncio.sleep(0)
        # Completion wakeup is queued first, then the cancel: CPython delivers the
        # cancellation at the task's next step, in FIFO order (anyio relies on this).
        fut.set_result(1)
        t1.cancel()
        fut2 = loop.create_future()
        t2 = asyncio.create_task(waiter("t2", fut2))
        await asyncio.sleep(0)
        loop.call_soon(t2.cancel)
        fut2.set_result(2)
        res = await asyncio.gather(t1, t2, return_exceptions=True)
        out.append(tuple(type(r).__name__ for r in res))
        return out

    return asyncio.run(main())


def test_task_cancel_with_completion_callback_queued(tmp_path):
    assert_differential(tmp_path, prog_cancel_with_completion_queued)


def prog_event_wait_order():
    async def main():
        ev = asyncio.Event()
        out = []

        async def w(i):
            await ev.wait()
            out.append(i)

        tasks = [asyncio.create_task(w(i)) for i in range(4)]
        await asyncio.sleep(0)
        ev.set()
        out.append("set")
        await asyncio.gather(*tasks)
        return out

    return asyncio.run(main())


def test_event_set_wait_order(tmp_path):
    assert assert_differential(tmp_path, prog_event_wait_order) == ["set", 0, 1, 2, 3]


# ---------------------------------------------------------------- timers (A04/A05)


def prog_due_timers_distinct_and_tied():
    """Already-due timers (no wall-clock wait under plain CPython) fire in `when` order."""

    def body(loop):
        out = []
        now = loop.time()
        loop.call_at(now - 0.001, out.append, "late")
        loop.call_at(now - 0.002, out.append, "mid")
        loop.call_at(now - 0.003, out.append, "early")
        loop.call_soon(loop.stop)
        loop.run_forever()
        return out

    return with_loop(body)


def test_due_timers_fire_in_deadline_order(tmp_path):
    assert assert_differential(tmp_path, prog_due_timers_distinct_and_tied) == ["early", "mid", "late"]


@pytest.mark.parametrize("seed", range(12))
def test_future_distinct_deadlines_in_order_every_seed(tmp_path, seed):
    async def main():
        loop = asyncio.get_running_loop()
        out = []
        loop.call_later(0.002, out.append, "2ms")
        loop.call_later(0.001, out.append, "1ms")
        loop.call_at(loop.time() + 0.0015, out.append, "1.5ms")

        async def op():
            await asyncio.sleep(0.001)
            return "done"

        out.append(await asyncio.wait_for(op(), timeout=0.002))
        await asyncio.sleep(0.003)
        return out

    for strategy in STRATEGIES:
        got, result = run_rewind(tmp_path / strategy, lambda: asyncio.run(main()), strategy=strategy, seed=seed)
        assert result.status == "pass", result.failure
        assert got == ["1ms", "done", "1.5ms", "2ms"], (strategy, seed)


def test_equal_deadlines_permuted_nothing_else(tmp_path):
    def program():
        def body(loop):
            out = []
            t = loop.time() + 0.01
            for name in "ABCD":
                loop.call_at(t, out.append, name)
            loop.call_at(t + 0.001, out.append, "after")
            loop.call_at(t - 0.001, out.append, "before")
            loop.call_at(t + 0.002, loop.stop)
            loop.run_forever()
            return out

        return with_loop(body)

    orders = set()
    for seed in range(16):
        got, result = run_rewind(tmp_path / str(seed), program, seed=seed)
        assert result.status == "pass"
        assert got[0] == "before" and got[-1] == "after"
        assert sorted(got[1:5]) == list("ABCD")
        orders.add(tuple(got[1:5]))
    assert len(orders) > 1, "exact ties are an undefined order and should be explored"


def test_cancelled_timer_accounting(tmp_path):
    def program():
        def body(loop):
            now = loop.time()
            handles = [loop.call_at(now + 0.001 * (i % 3), lambda: None) for i in range(30)]
            for h in handles[1::2]:
                h.cancel()
            loop.call_at(now + 0.01, loop.stop)
            loop.run_forever()
            return loop._timer_cancelled_count, len(loop._scheduled)

        return with_loop(body)

    got, result = run_rewind(tmp_path, program, seed=3)
    assert result.status == "pass"
    assert got == (0, 0)


# ---------------------------------------------------------------- liveness (A03)


@pytest.mark.parametrize("step_cost_ns", [0, 1_000])
def test_self_rescheduling_callback_cannot_starve_timer(tmp_path, step_cost_ns):
    def program():
        def body(loop):
            turns = [0]

            def again():
                turns[0] += 1
                loop.call_soon(again)

            loop.call_soon(again)
            loop.call_later(0.1, loop.stop)
            loop.run_forever()
            return turns[0], loop.time()

        return with_loop(body)

    (turns, vt), result = run_rewind(tmp_path, program, step_cost_ns=step_cost_ns)
    assert result.status == "pass", result.failure
    assert vt >= 0.1
    assert turns <= 64 * 101 + 64


@pytest.mark.parametrize("step_cost_ns", [0, 1_000])
def test_sleep0_poll_loop_sees_call_later_flag(tmp_path, step_cost_ns):
    async def main():
        loop = asyncio.get_running_loop()
        flag = []
        loop.call_later(0.05, flag.append, True)
        polls = 0
        while not flag:
            polls += 1
            await asyncio.sleep(0)
        return polls, loop.time()

    (polls, vt), result = run_rewind(tmp_path, lambda: asyncio.run(main()), step_cost_ns=step_cost_ns)
    assert result.status == "pass", result.failure
    assert vt >= 0.05
    assert polls <= 64 * 51 + 64


def prog_spin_with_timed_queue_wait():
    q = queue.Queue()
    seen = []

    def waiter():
        try:
            q.get(timeout=0.1)
            seen.append("item")
        except queue.Empty:
            seen.append("empty")

    th = threading.Thread(target=waiter)
    th.start()

    async def main():
        loop = asyncio.get_running_loop()
        while not seen:
            await asyncio.sleep(0)
        return loop.time()

    vt = asyncio.run(main())
    th.join()
    return seen, vt


@pytest.mark.parametrize("step_cost_ns", [0, 1_000])
@pytest.mark.parametrize("strategy", STRATEGIES)
def test_spinning_loop_lets_timed_thread_wait_expire(tmp_path, step_cost_ns, strategy):
    for seed in range(3):
        (seen, vt), result = run_rewind(
            tmp_path / str(seed), prog_spin_with_timed_queue_wait,
            strategy=strategy, seed=seed, step_cost_ns=step_cost_ns, max_steps=2_000,
        )
        assert result.status == "pass", (seed, result.failure)
        assert seen == ["empty"]
        assert vt >= 0.09


@pytest.mark.parametrize("step_cost_ns", [0, 1_000])
def test_spinner_with_nothing_pending_hits_step_budget(tmp_path, step_cost_ns):
    def program():
        def body(loop):
            def again():
                loop.call_soon(again)

            loop.call_soon(again)
            loop.run_forever()

        return with_loop(body)

    # The session absorbs the scheduler abort and reports it as the run's verdict.
    with session(tmp_path, max_steps=50, step_cost_ns=step_cost_ns) as run:
        program()
    assert run.result is not None and run.result.status == "timeout"
    assert run.result.failure is not None
    # F-PY-13: every loop turn that runs a handle is a scheduler step, so max_steps bounds it.
    assert run.result.failure.kind == "step_budget_exhausted"
    assert run.result.steps == 50


# ---------------------------------------------------------------- replay


def prog_ties_and_spin():
    seen, vt = prog_spin_with_timed_queue_wait()

    def body(loop):
        out = []
        t = loop.time() + 0.001
        for name in "ABC":
            loop.call_at(t, out.append, name)
        loop.call_at(t, loop.stop)
        loop.run_forever()
        return out

    return seen, with_loop(body)


def test_same_seed_same_hash_and_replay(tmp_path):
    _, first = run_rewind(tmp_path / "a", prog_ties_and_spin, seed=5)
    _, second = run_rewind(tmp_path / "b", prog_ties_and_spin, seed=5)
    assert first.status == second.status == "pass"
    assert first.event_hash == second.event_hash
    events = (tmp_path / "a" / "events.jsonl").read_text()
    assert "asyncio.spin_advance" in events
    _, replayed = run_rewind(
        tmp_path / "r", prog_ties_and_spin, mode="replay", seed=5,
        parent_schedule_path=tmp_path / "a" / "schedule.bin",
    )
    assert replayed.status == "pass"
    assert replayed.event_hash == first.event_hash


# ---------------------------------------------------------------- opt-in legacy mode


def event_stream(run_dir):
    out = []
    for line in (run_dir / "events.jsonl").read_text().splitlines():
        ev = json.loads(line)
        if ev.get("kind") == "RUN_START":
            ev.pop("detail", None)
        out.append(json.dumps(ev, sort_keys=True))
    return tuple(out)


def lost_update_program():
    async def main():
        state = {"n": 0}

        async def worker(warmup):
            for _ in range(warmup):
                await asyncio.sleep(0)
            for _ in range(5):
                val = state["n"]
                await asyncio.sleep(0)
                state["n"] = val + 1

        await asyncio.gather(worker(0), worker(5))
        assert state["n"] == 10, f"Lost update: {state['n']}"

    asyncio.run(main())


def test_order_chaos_is_explicit_opt_in(tmp_path):
    assert "asyncio-order-chaos" in scheduler.VALID_FAULT_INJECT
    lost_update_program()  # plain CPython: FIFO makes the lost update impossible

    # event_hash covers RUN_START's "seed=N" detail, so compare the execution itself:
    # every seed must produce the one event stream CPython's FIFO order implies.
    streams = set()
    for seed in range(12):
        with session(tmp_path / f"default-{seed}", seed=seed) as run:
            assert run.scheduler.asyncio_order_chaos is False
            lost_update_program()
        assert run.result.status == "pass"
        # F-PY-13: loop turns are recorded steps (one per turn that runs handles), the same for every seed.
        assert run.result.steps > 0
        streams.add(event_stream(tmp_path / f"default-{seed}"))
    assert len(streams) == 1

    with session(tmp_path / "all", seed=1, fault_inject=["all"]) as run:
        assert run.scheduler.asyncio_order_chaos is False

    failing = None
    for seed in range(20):
        rdir = tmp_path / f"chaos-{seed}"
        res = runtime.RewindSession(
            run_dir=rdir, include_paths=[tmp_path], seed=seed, fault_inject=["asyncio-order-chaos"],
        ).run(lost_update_program)
        if res.status == "fail":
            failing = (seed, rdir, res)
            break
    assert failing is not None, "asyncio-order-chaos should still find the legacy lost update"
    seed, rdir, res = failing
    rep = runtime.RewindSession(
        run_dir=tmp_path / "chaos-replay", include_paths=[tmp_path], mode="replay", seed=seed,
        fault_inject=["asyncio-order-chaos"], parent_schedule_path=rdir / "schedule.bin",
    ).run(lost_update_program)
    assert rep.status == "fail"
    assert rep.event_hash == res.event_hash


# ---------------------------------------------------------------- audit probe 1


def test_audit_probe1_cpython_equivalent(tmp_path):
    class Sink:
        path = tmp_path / "dummy"

        def emit(self, **kw):
            pass

        def write_decision(self, *args):
            pass

    sched = scheduler.RewindScheduler(
        mode="run", strategy="wakeup", seed=0, depth=3, max_steps=1000,
        timeout_virtual_ns=10**10, schedule_writer=Sink(), event_writer=Sink(), unmanaged_block_ms=0,
    )
    patch.install_patches()
    sched.start()
    loop = None
    th = None
    try:
        q = queue.Queue()
        seen = []

        def waiter():
            try:
                q.get(timeout=0.1)
            except queue.Empty:
                seen.append("expired")

        th = threading.Thread(target=waiter)
        th.start()
        for _ in range(8):
            if sched._threads[1].state == "blocked":
                break
            sched.yield_point()
        assert sched._threads[1].state == "blocked"

        loop = asyncio.new_event_loop()
        out = []
        loop.call_soon(out.append, "A")
        loop.call_soon(out.append, "B")
        loop._run_once()
        assert (out, len(loop._ready)) == (["A", "B"], 0)

        def again():
            loop.call_soon(again)

        loop.call_soon(again)
        loop.call_later(0.1, out.append, "timer")
        turns = 0
        while "timer" not in out:
            turns += 1
            assert turns <= 64 * 101 + 64, "timer starved by a zero-cost spin"
            loop._run_once()
        assert sched.virtual_time_ns >= 100_000_000
        assert seen == ["expired"]
        th.join()
        th = None
    finally:
        scheduler._set_active_scheduler(None)
        if loop is not None:
            loop.close()
        patch.uninstall_patches()


# ---------------------------------------------------------------- anyio (optional)


def test_anyio_differential(tmp_path):
    anyio = pytest.importorskip("anyio")

    def program():
        out = []

        async def child(name, delay):
            try:
                await anyio.sleep(delay)
                out.append((name, "done"))
            except anyio.get_cancelled_exc_class():
                out.append((name, "cancelled"))
                raise

        async def main():
            async with anyio.create_task_group() as tg:
                tg.start_soon(child, "a", 0.001)
                tg.start_soon(child, "b", 0.002)
                await anyio.lowlevel.checkpoint()
            with anyio.move_on_after(0.001) as scope:
                await anyio.sleep(0.01)
            out.append(("move_on", scope.cancelled_caught))
            try:
                with anyio.fail_after(0.001):
                    await anyio.sleep(0.01)
            except TimeoutError:
                out.append(("fail_after", "timeout"))
            event = anyio.Event()
            async with anyio.create_task_group() as tg:
                async def woken():
                    try:
                        await event.wait()
                        await anyio.lowlevel.checkpoint()
                        out.append(("woken", "ran"))
                    except anyio.get_cancelled_exc_class():
                        out.append(("woken", "cancelled"))
                        raise

                tg.start_soon(woken)
                await anyio.lowlevel.checkpoint()
                event.set()
                tg.cancel_scope.cancel()
            out.append("end")

        anyio.run(main)
        return out

    expected = program()
    for seed in range(20):
        got, result = run_rewind(tmp_path / str(seed), program, seed=seed)
        assert result.status == "pass", (seed, result.failure)
        assert got == expected, seed
