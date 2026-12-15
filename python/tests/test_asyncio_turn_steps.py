"""An asyncio loop turn is a scheduler step; the spin clock quantum scales (F-PY-13).

Every patched loop turn that runs at least one ready handle records one YIELD decision
by the loop thread (op ``asyncio.turn``): pure-asyncio runs have ``steps > 0``, the turns
are in schedule.bin, replay consumes them, and ``max_steps`` bounds loop turns. A spin
that waits on a pending deadline advances the virtual clock by a quantum that doubles
while the spin continues and drops back to 1 ms when the program reads the clock.
"""

import asyncio
import json
import threading

import pytest

from rewindpy import patch, protocol, runtime, scheduler

STRATEGIES = ("pct", "random", "wakeup")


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


def run_status(path, program, **options):
    """Run without propagating the program's exception; return the result."""
    return runtime.RewindSession(run_dir=path, include_paths=[path], **options).run(program)


def events(run_dir):
    return [json.loads(line) for line in (run_dir / "events.jsonl").read_text().splitlines() if line.strip()]


def decision_count(run_dir):
    _, decisions = protocol.read_schedule_bin(run_dir / "schedule.bin")
    return len(decisions)


def turn_events(run_dir):
    return [ev for ev in events(run_dir) if ev.get("op") == "asyncio.turn"]


_CHAIN_TARGET_TURNS = [0]


def chain_program(turns):
    """A loop that runs exactly `turns` turns: each callback schedules the next, the last stops."""

    def program():
        # Store turn limit outside cb's closure so replay compares identical callbacks until turn count diverges.
        _CHAIN_TARGET_TURNS[0] = turns
        loop = asyncio.new_event_loop()
        out = []
        try:
            def cb(i):
                out.append(i)
                if i + 1 < _CHAIN_TARGET_TURNS[0]:
                    loop.call_soon(cb, i + 1)
                else:
                    loop.stop()

            loop.call_soon(cb, 0)
            loop.run_forever()
        finally:
            loop.close()
        return out

    return program


async def sleeps_then(n, fail):
    for _ in range(n):
        await asyncio.sleep(0)
    assert not fail, "deterministic asyncio failure"


# ---------------------------------------------------------------- turns are steps


def test_loop_turns_are_steps_exact_count(tmp_path):
    out, result = run_rewind(tmp_path, chain_program(7))
    assert out == chain_program(7)() == list(range(7))
    assert result.status == "pass", result.failure
    assert result.steps == 7
    assert decision_count(tmp_path) == 7
    turns = turn_events(tmp_path)
    assert len(turns) == 7
    assert [ev["tid"] for ev in turns] == ["T0"] * 7


@pytest.mark.parametrize("fail", [False, True])
def test_pure_asyncio_pass_and_fail_record_steps(tmp_path, fail):
    result = run_status(tmp_path, lambda: asyncio.run(sleeps_then(5, fail)))
    assert result.status == ("fail" if fail else "pass"), result.failure
    if fail:
        assert result.failure.kind == "assertion"
    assert result.steps > 0
    # Every step of a pure single-threaded asyncio program is a loop turn.
    assert len(turn_events(tmp_path)) == result.steps
    assert decision_count(tmp_path) == result.steps


def test_step_cost_is_charged_once_per_turn(tmp_path):
    seen = []

    def program():
        loop = asyncio.new_event_loop()
        try:
            def cb(i):
                seen.append(scheduler.get_active_scheduler().virtual_time_ns)
                if i < 9:
                    loop.call_soon(cb, i + 1)
                else:
                    loop.stop()

            loop.call_soon(cb, 0)
            loop.run_forever()
        finally:
            loop.close()

    _, result = run_rewind(tmp_path, program, step_cost_ns=1_000)
    assert result.status == "pass", result.failure
    assert result.steps == 10
    assert [b - a for a, b in zip(seen, seen[1:])] == [1_000] * 9


# ---------------------------------------------------------------- replay


def test_same_seed_same_hash_replay_and_turn_count_divergence(tmp_path):
    first = run_status(tmp_path / "a", chain_program(10), seed=3)
    second = run_status(tmp_path / "b", chain_program(10), seed=3)
    assert first.status == second.status == "pass"
    assert first.steps == 10
    assert first.event_hash == second.event_hash
    parent = tmp_path / "a" / "schedule.bin"

    replayed = run_status(tmp_path / "r", chain_program(10), mode="replay", seed=3, parent_schedule_path=parent)
    assert replayed.status == "pass", replayed.failure
    assert replayed.event_hash == first.event_hash

    more = run_status(tmp_path / "more", chain_program(12), mode="replay", seed=3, parent_schedule_path=parent)
    assert more.status == "divergence", more.failure
    assert more.failure.kind == "divergence"
    assert more.failure.step == 11

    fewer = run_status(tmp_path / "fewer", chain_program(8), mode="replay", seed=3, parent_schedule_path=parent)
    assert fewer.status == "divergence", fewer.failure
    assert fewer.failure.kind == "divergence"
    assert fewer.failure.step == 9


def test_failing_asyncio_run_replays_to_the_same_failure(tmp_path):
    first = run_status(tmp_path / "a", lambda: asyncio.run(sleeps_then(4, True)), seed=1)
    assert first.status == "fail"
    replayed = run_status(
        tmp_path / "r", lambda: asyncio.run(sleeps_then(4, True)), mode="replay", seed=1,
        parent_schedule_path=tmp_path / "a" / "schedule.bin",
    )
    assert replayed.status == "fail"
    assert replayed.steps == first.steps
    assert replayed.event_hash == first.event_hash


# ---------------------------------------------------------------- budget


@pytest.mark.parametrize("step_cost_ns", [0, 1_000])
def test_spinner_with_nothing_pending_ends_with_step_budget(tmp_path, step_cost_ns):
    async def spin():
        while True:
            await asyncio.sleep(0)

    result = run_status(tmp_path, lambda: asyncio.run(spin()), max_steps=300, step_cost_ns=step_cost_ns)
    assert result.status == "timeout"
    assert result.failure is not None and result.failure.kind == "step_budget_exhausted"
    assert result.steps == 300


# ---------------------------------------------------------------- spin quantum


@pytest.mark.parametrize("step_cost_ns", [0, 1_000])
def test_sleep0_poll_waits_5s_timer_within_default_budget(tmp_path, step_cost_ns):
    async def main():
        loop = asyncio.get_running_loop()
        flag = []
        loop.call_later(5.0, flag.append, True)
        polls = 0
        while not flag:
            polls += 1
            await asyncio.sleep(0)
        return polls, loop.time()

    (polls, vt), result = run_rewind(tmp_path, lambda: asyncio.run(main()), step_cost_ns=step_cost_ns)
    assert result.status == "pass", result.failure
    assert vt >= 5.0
    # Geometric quantum: about 13 advances of 64 spin turns each, not 5,000.
    assert polls <= 64 * 16
    assert result.steps <= 64 * 16 + 16
    advances = [ev for ev in events(tmp_path) if ev.get("op") == "asyncio.spin_advance"]
    deltas = [int(ev["res"].split("=")[1]) for ev in advances]
    assert deltas[:4] == [1_000_000, 2_000_000, 4_000_000, 8_000_000]


@pytest.mark.parametrize("strategy", STRATEGIES)
def test_clock_polling_spinner_leaves_before_far_timer(tmp_path, strategy):
    async def main():
        loop = asyncio.get_running_loop()
        fired = []
        loop.call_later(5.0, fired.append, True)
        t0 = loop.time()
        while loop.time() < t0 + 0.05:
            await asyncio.sleep(0)
        return loop.time() - t0, list(fired)

    for seed in range(4):
        (elapsed, fired), result = run_rewind(
            tmp_path / str(seed), lambda: asyncio.run(main()), strategy=strategy, seed=seed
        )
        assert result.status == "pass", (seed, result.failure)
        # CPython leaves the loop at about 50 ms, long before the 5 s timer fires.
        assert 0.05 <= elapsed < 0.06, (seed, elapsed)
        assert fired == [], seed


# ---------------------------------------------------------------- threads between turns


def prog_loop_and_thread():
    log = []

    def worker():
        log.append("T")

    async def main():
        th = threading.Thread(target=worker)
        th.start()
        for i in range(4):
            log.append(f"L{i}")
            await asyncio.sleep(0)
        return th

    th = asyncio.run(main())
    th.join()
    return log


def test_managed_thread_runs_between_loop_turns(tmp_path):
    loop_order = ["L0", "L1", "L2", "L3"]
    positions = set()
    for strategy in STRATEGIES:
        for seed in range(12):
            log, result = run_rewind(tmp_path / f"{strategy}-{seed}", prog_loop_and_thread, strategy=strategy, seed=seed)
            assert result.status == "pass", (strategy, seed, result.failure)
            # Plain CPython may interleave the worker anywhere; the loop's own order never changes.
            assert sorted(log) == sorted(loop_order + ["T"]), (strategy, seed, log)
            assert [x for x in log if x != "T"] == loop_order, (strategy, seed, log)
            positions.add(log.index("T"))
    # The worker ran strictly between two loop turns for some schedule.
    assert positions & {1, 2, 3}, positions
