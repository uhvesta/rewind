# Rewind Flakiness & Concurrency Debugging Rules

Whenever diagnosing or fixing a flaky test, race condition, deadlock, virtual-time
timeout, or flaky Gradle build in a Java/JVM/Gradle or Python/`uv` project, use
the `rewind` MCP server (`rewind_check`, `rewind_why_no_repro`, `rewind_where`,
`rewind_events`, `rewind_replay`, `rewind_fork`, `rewind_ls`,
`rewind_gradle_check_build`) instead of ad-hoc sleep loops or guesswork:

1. **Activate the matching skill first**:
   - `rewind-debug` for flaky concurrent tests, data races, deadlocks, virtual-time timeouts, or nondeterministic ordering.
   - `rewind-gradle-build` for flaky Gradle task ordering, missing `dependsOn` / `mustRunAfter` edges, or nondeterministic build outputs.
   - `rewind-repro` for reproducing CI/local Gradle failures from `rewind-capsule/v1` snapshots, diagnosing all-pass runs (`rewind_why_no_repro`), or managing `rewind install-gradle --always-on`.
   - `rewind-boundary` for async executor boundaries, CI queue delays, `--port-isolation`, `--fault-spec` HTTP/gRPC faults, `--snapshot-mode` (`turbo`/`criu`/`vm`), or `jdk-fetch` hermetic toolchains.
2. **Mandatory diagnosis order**:
   - Reproduce or discover a failing `run_id` via `rewind_check` or `rewind_ls`. If `rewind_check` passes without reproducing or reports `target_not_reached`, call `rewind_why_no_repro` to inspect `target_reached`, threads/callbacks, external boundaries, virtual clock, and schedule diversity.
   - Use `rewind triage` early: for `statistical_hypothesis` (statistical/tolerance failures with entropy reads), pin RNG seeds or adjust alpha rather than running schedule seed sweeps; for `environment_failure` (`bind_collision`, wall timeout, infra/OOM), resolve the environment collision before blaming schedule ordering.
   - **Always call `rewind_where` at `decidingStep` before editing source code.**
   - Do not dump raw `events.jsonl` or `schedule.txt` files directly; use `rewind_where` first and narrow `rewind_events` queries (`<= 30` steps) only if needed.
3. **Rule out deterministic bugs early**: `decidingStep == 0` indicates a deterministic single-threaded bug **only** when `steps > 0`, `replayable == true`, and `unmanaged_threads_observed` is 0/absent (then stop running schedule seeds and debug as deterministic single-threaded logic). If `steps == 0`, `replayable == false`, or unmanaged threads were observed, threads ran outside Rewind's managed boundary—do **not** conclude it is single-threaded (check `unmanaged_threads_observed`, `-javaagent` / `--preempt-on line`, `rewind triage`, or `rewind audit-blindspots`).
4. **Store locations**: `rewindpy` / `rewindjvm` write to `.rewind-rt/runs`; Gradle `rewindCheck` writes to `.rewind/runs`.
5. **Proof bar before concluding**:
   - Concurrency / test flakiness: re-run `rewind_check` with **`seeds >= 200`** (`failed == 0`, guided by 95% confidence bounds computed strictly over `OutcomeBreakdown` `valid_runs = target_pass + target_failure`—never counting `target_not_reached`, `instrumentation_abort`, `environment_failure`, or `harness_error` as valid passing schedules—plus adaptive seed scaling when pre-fix failure rates are low) and the standard uninstrumented test suite.
   - Gradle build flakiness: re-run `rewind_gradle_check_build` with **`seeds >= 10`** (`failed == 0`, `output_variants <= 1`).
6. **Do not suppress determinism errors**: treat `unmanaged_error` (raw OS threads, blocking syscalls) and `divergence` (leaked wall clock / external state) as real bugs to fix. Note that `harness_error`, `instrumentation_abort`, `environment_failure`, and `target_not_reached` are non-passing outcomes excluded from `valid_runs` (`harness_error` means the agent/worker failed before the test ran, not a test bug).
