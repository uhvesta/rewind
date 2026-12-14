# Rewind Flakiness & Concurrency Debugging Rules

Whenever diagnosing or fixing a flaky test, race condition, deadlock, virtual-clock timeout, or flaky Gradle build in a JVM/Gradle or Python/`uv` project, use the `rewind` CLI (`rewind check`, `rewind hunt`, `rewind repro`, `rewind inspect` [`ls`, `where`, `events`, `diff`, `why-no-repro`, `slice`], `rewind replay` [`fork`, `fork-sweep`, `minimize`], `rewind prove` [`build`], `rewind bisect` [`order`, `parallel`, `tasks`, `time`, `change`], `rewind build` [`check`, `diagnose`, `verify`, `classpath`, `syscalls`, `diff`], `rewind triage` [`diff`], `rewind setup` [`gradle`, `pytest`, `skills`, `doctor`, `jdk`]; pass `--json` for structured output) instead of ad-hoc sleep loops or guesswork. Treat `rewind --help` and `rewind <cmd> --help` as the Single Source of Truth (SOT) for flags and syntax.

1. **Activate the matching skill first**:
   - `rewind-debug`: in-process/single-suite test races, deadlocks, sleep/virtual-clock timing, order pollution, unseeded randomness, or statistical flakes.
   - `rewind-gradle-build`: Gradle task failures, classpath ABI conflicts, task-order dependencies, undeclared I/O, cache relocatability, or artifact nondeterminism.
   - `rewind-repro`: reproducing `rewind-capsule/v1` snapshots (`capsule-v1.json`), `[PROVEN]` vs `[candidate]` culprit ranges, `inspect why-no-repro` all-pass diagnosis, and `setup gradle --always-on`.
   - `rewind-boundary`: composable opt-in controls for async executors, queue delays, `--port-isolation`, `--fault-spec`, `--snapshot-mode turbo`, and `setup jdk` hermetic JDKs.
2. **Mandatory diagnosis order**:
   - Triage or reproduce first via `rewind triage`, `rewind build diagnose`, `rewind repro`, `rewind check`, or `rewind inspect ls`. If `rewind check` passes without reproducing or reports `target_not_reached`, run `rewind inspect why-no-repro` to inspect `target_reached`, threads/callbacks, external boundaries, virtual clock, and schedule diversity.
   - Route by triage class: treat `statistical_hypothesis` with RNG seed pinning or alpha adjustments rather than schedule sweeps; resolve `environment_failure` (port/file collisions, wall timeouts, OOM/infra) before blaming schedule ordering.
   - **Always run `rewind inspect where <run_id> --step <decidingStep>` before editing source code.** Never dump raw `events.jsonl` or `schedule.txt` directly; keep follow-up `rewind inspect events` queries bounded (`<= 30` steps).
3. **Rule out deterministic bugs early**: `decidingStep == 0` indicates a deterministic single-threaded bug **only** when `steps > 0`, `replayable == true`, and `unmanaged_threads_observed` is 0/absent (then stop sweeping schedules and debug single-threaded logic). Otherwise execution escaped Rewind's managed boundary—inspect unmanaged threads/callbacks, instrumentation boundaries, or `rewind inspect why-no-repro`.
4. **Store locations**: `.rewind-rt/runs` (CLI) and `.rewind/runs` / `build/reports/rewind/runs` (Gradle).
5. **Proof bar before concluding**:
   - Concurrency / test flakiness: re-run `rewind check` with **`--seeds >= 200`** (`failed == 0`, 95% CI strictly over 7-class `OutcomeBreakdown` `valid_runs = target_pass + target_failure`—never counting `target_not_reached`, `instrumentation_abort`, `environment_failure`, `harness_error`, or `step_budget_exhausted` as valid passes) plus the uninstrumented test suite.
   - Gradle builds: re-run `rewind build check` with **`--seeds >= 10`** (`failed == 0`, `output_variants <= 1`).
   - Counterfactual proofs: re-verify any saved `proof.json` via `rewind prove --verify <proof.json>` expecting `FIXED`.
6. **Do not suppress determinism errors**: treat `unmanaged_error` and `divergence` as real bugs to fix; treat `harness_error` as an agent/worker failure before the test ran rather than a test bug.
