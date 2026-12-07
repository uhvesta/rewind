---
name: rewind-debug
description: >-
  Diagnose and fix flaky multi-threaded tests, race conditions, deadlocks,
  virtual-clock timing bugs, and unseeded randomness in Java/JVM and Python/uv
  projects using Rewind MCP tools (`rewind_check`, `rewind_where`,
  `rewind_events`, `rewind_replay`, `rewind_fork`, `rewind_ls`). Use whenever a
  test fails intermittently, deadlocks, depends on sleep timing, or exhibits
  non-deterministic ordering.
compatibility: "Requires rewind-mcp on PATH (or target/release/rewind-mcp) with rewindjvm, rewindpy, and rewind-agent-all.jar."
---

# Rewind Deterministic Concurrency Debugging

Rewind executes multi-threaded tests under a single cooperative token
controlling scheduling (`PCT depth=3` or `random`), synchronization (`synchronized`,
`ReentrantLock`, `threading.Lock`, queues), virtual time (`Thread.sleep`,
`time.sleep`, `nanoTime`, `monotonic`), and randomness (`Random`, `random`,
`PYTHONHASHSEED`). Every run records `schedule.bin` and canonical `events.jsonl`
verified by SHA-256 `eventHash`.

## Non-Negotiable Workflow

1. **Locate or reproduce a failing run**:
   - Check existing failures first via `rewind_ls(status="fail")` (or omit `status` to catch `deadlock`, `timeout`, or `unmanaged_error`).
   - Otherwise run `rewind_check(target=..., seeds=50, strategy="pct")`.
   - Target formats:
     - **Python (`uv` / `pytest`)**: `tests/test_counter.py::test_counter_buggy` or `script.py`
     - **JVM (JUnit 5 / method)**: `dev.rewind.examples.CounterTest#counterBuggy` (pass `junit=true`; in Gradle builds you may also run `./gradlew rewindCheck -Prewind.test=...`, which writes to `.rewind/runs`).
2. **Always call `rewind_where` BEFORE editing code**:
   - Pass `run_id = firstFailure.runId` and `step = decidingStep` (fall back to `failure.step` if `decidingStep` is absent), plus `compare_run_id = passingForkRunId` when available.
   - Read the reconstructed `threads` state (`state`, `held_resources`, `waiting_on`, `last_loc`), `event_at_step`, `surrounding_events`, and `source_snippet` instead of dumping raw `events.jsonl` or `schedule.txt`.
3. **Verify causality or replay parity when needed**:
   - If `decidingStep` is absent (`decidingRange` returned) or external state may have leaked, call `rewind_replay(run_id=..., repeat=5)` to verify `identical=true`.
   - To confirm a causal branch point, call `rewind_fork(run_id=..., step=decidingStep - 1, seed=0)` and compare against the failing parent with `rewind_where`.
   - Only call `rewind_events` when `rewind_where` needs wider history; always bound `[from, to]` (`<= 30` steps) or filter by `thread`, `kind`, or `resource`.
4. **Fix the root cause cleanly**:
   - **Data race / check-then-act** (`MEM_READ` followed by stale `MEM_WRITE` on shared `res`): synchronize the full read-modify-write or check-then-act critical section under one lock/monitor or atomic CAS.
   - **Deadlock** (`status = "deadlock"`, `failure.deadlock.cycle` naming `T1`/`T2` and `lock:1`/`lock:2`): enforce a total canonical lock acquisition order (e.g., sort locks by resource ID).
   - **Virtual-clock timeout / sleep race** (`SLEEP` + `CLOCK_JUMP` ending in assertion): remove `Thread.sleep` / `time.sleep` synchronization barriers; await explicit completion (`Thread.join()`, `CountDownLatch`, `CompletableFuture`, `Condition`, or `threading.Event`).
   - **Unseeded randomness / hash order** (`RANDOM` event or `PYTHONHASHSEED` variance): seed PRNG explicitly for reproducible sequences, or assert order-independent invariants (`sorted(...)`).
   - **Unmanaged thread or blocking syscall** (`status = "unmanaged_error"`): spawn workers via managed `Thread`/`ExecutorService`/`threading.Thread` and avoid unbounded blocking syscalls while holding the scheduler token.
5. **Prove the fix (`seeds >= 200`)**:
   - Re-run `rewind_check(target=..., seeds=200, strategy="pct")` and confirm **200/200 passing** (`failed == 0`).
   - Also run the standard uninstrumented test suite (`uv run pytest`, `./gradlew test`, or `bazel test`).

## Reading `decidingStep` & `firstDivergence`

- `decidingStep = K`: forks at `0..K-1` can still pass, whereas forks from `K` onward fail deterministically -> `event[step = K]` is the exact racing operation.
- `decidingStep = 0`: every fork fails from step `0` -> **this is NOT a concurrency race**; stop running schedule seeds and debug as deterministic single-threaded logic.
- `status = "divergence"` on replay: the test bypassed instrumentation or leaked external/static state across runs; inspect `divergence.step` with `rewind_where`.

## Decision Table: `rewind_where` + `rewind_fork` vs. Traditional Debugger

| Symptom / Failure Pattern | `rewind_where` + `rewind_fork` Sufficient? | Reach for Traditional Debugger (`jdb`/IDE/`pdb`/`lldb`)? |
| --- | --- | --- |
| **Data race / check-then-act** (`assertion`, torn increment, duplicate cache load) | **Yes.** `decidingStep` + `rewind_where` pinpoints the racing `MEM_READ`/`MEM_WRITE` line & `res`; `rewind_fork(step=decidingStep-1)` confirms causality. | Rarely — only if deep multi-object heap graphs must be inspected live. |
| **Lock-order deadlock** (`status = "deadlock"`) | **Yes.** `failure.deadlock.cycle` and `rewind_where.threads` show exact `held_resources` / `waiting_on` edges (`T1`/`T2`, `lock:1`/`lock:2`) and line numbers. | Only if locks are acquired through dynamic proxies/reflection where static `loc` is opaque. |
| **Sleep / timeout race** (`SLEEP`, `CLOCK_JUMP`) | **Yes.** Virtual clock jumps `Thread.sleep`/`time.sleep` in `<1 ms` and records exact wakeup ordering in `events.jsonl`. | **No.** Real-time breakpoints destroy virtual-clock timing and hide sleep races. |
| **Unseeded PRNG / collection order** (`RANDOM`, `PYTHONHASHSEED`) | **Yes.** Fixed `seed` reproduces the exact failure; `rewind_events(kind="RANDOM")` + `rewind_where` finds the call site. | No. |
| **Unmanaged thread / blocking syscall** (`status = "unmanaged_error"`) | **Usually.** Watchdog captures the offending thread and location where execution stalled or escaped instrumentation. | **Yes, if inside JNI / C-extension / native syscall** requiring `lldb` or native stack dumps. |
| **Schedule-independent logic bug** (`decidingStep = 0`) | **Use only to rule out concurrency.** Immediately stop exploring schedules. | **Yes.** Debug normally with `pytest --pdb`, IDE breakpoints, or unit assertions. |
| **Replay divergence** (`identical = false`) | **Call `rewind_where(step=divergence.step)` first** to find leaked wall-clock calls, unpatched static caches, or temp files. | **Yes, if non-determinism lives in native FFI/C++** invisible to JVM/Python hooks. |
