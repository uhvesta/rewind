# Rewind Flakiness & Concurrency Debugging Rules

Whenever diagnosing or fixing a flaky test, race condition, deadlock, virtual-time
timeout, or flaky Gradle build in a Java/JVM/Gradle or Python/`uv` project, use
the `rewind` MCP server (`rewind_check`, `rewind_where`, `rewind_events`,
`rewind_replay`, `rewind_fork`, `rewind_ls`, `rewind_gradle_check_build`) instead
of ad-hoc sleep loops or guesswork:

1. **Activate the matching skill first**:
   - `rewind-debug` for flaky concurrent tests, data races, deadlocks, virtual-time timeouts, or nondeterministic ordering.
   - `rewind-gradle-build` for flaky Gradle task ordering, missing `dependsOn` / `mustRunAfter` edges, or nondeterministic build outputs.
2. **Mandatory diagnosis order**:
   - Reproduce or discover a failing `run_id` via `rewind_check` or `rewind_ls`.
   - **Always call `rewind_where` at `decidingStep` before editing source code.**
   - Do not dump raw `events.jsonl` or `schedule.txt` files directly; use `rewind_where` first and narrow `rewind_events` queries (`<= 30` steps) only if needed.
3. **Rule out deterministic bugs early**: if `decidingStep == 0`, stop running schedule seeds and debug as deterministic single-threaded logic.
4. **Store locations**: `rewindpy` / `rewindjvm` write to `.rewind-rt/runs`; Gradle `rewindCheck` writes to `.rewind/runs`.
5. **Proof bar before concluding**:
   - Concurrency / test flakiness: re-run `rewind_check` with **`seeds >= 200`** (`failed == 0`) plus the standard uninstrumented test suite.
   - Gradle build flakiness: re-run `rewind_gradle_check_build` with **`seeds >= 10`** (`failed == 0`, `output_variants <= 1`).
6. **Do not suppress determinism errors**: treat `unmanaged_error` (raw OS threads, blocking syscalls) and `divergence` (leaked wall clock / external state) as real bugs to fix.
