# Rewind (`rewindjvm` / `rewindpy`) — Copilot Instructions

This repository implements deterministic concurrency testing, exact SHA-256
`eventHash` replay, deciding-step analysis, step-level schedule forking, and
Gradle task-order flakiness search for **JVM** (`rewindjvm`, Java 17, Gradle 8.12),
**Python** (`rewindpy`, `uv`, CPython 3.12+/3.13), and **Bazel 9**.

## Key Commands

- Build all artifacts (Rust CLIs + Java agent/plugin): `./scripts/build_all.sh`
- Run Rust workspace tests: `cargo test --workspace`
- Verify plugin skill/agent sync: `./scripts/sync_plugin_assets.sh --check`
- Python check: `(cd examples/py-uv-project && ../../target/release/rewindpy check --seeds 200 --jobs 4 tests/test_counter.py::test_counter_fixed)`
- Gradle checks: `(cd examples/jvm-gradle-project && ./gradlew rewindCheck && ./gradlew rewindCheckBuild -Prewind.buildTasks=:subproject-a:produceSharedArtifact,:subproject-b:consumeSharedArtifactFixed -Prewind.seeds=8)`

## Debugging Flaky Tests & Builds with Rewind

Use the `rewind` CLI across its 10 top-level commands (`check`, `hunt`, `repro`, `inspect` [`ls`, `where`, `events`, `diff`, `why-no-repro`, `slice`], `replay` [`fork`, `fork-sweep`, `minimize`], `prove` [`build`], `bisect`, `build` [`check`, `diagnose`, `verify`, `classpath`, `syscalls`, `diff`], `triage` [`diff`], `setup`; pass `--json` for structured output):

1. **Use Rewind CLI + skills first**: Follow skills `rewind-debug` (test races/deadlocks/timeouts) and `rewind-gradle-build` (Gradle build-order & output-hash flakiness).
2. **Inspect `decidingStep` before editing**: Always run `rewind inspect where <run_id> --step <decidingStep>` before changing code. Never read full `events.jsonl` traces into context.
3. **Rule out deterministic bugs early**: If `decidingStep == 0`, stop exploring schedules and debug as deterministic single-threaded code.
4. **Store paths**: Rust CLIs store runs in `.rewind-rt/runs`; Gradle `rewindCheck` stores runs in `.rewind/runs`.
5. **Verification bar**:
   - Concurrency fix: `rewind check --seeds 200 ...` (`failed == 0`) + normal uninstrumented test pass.
   - Gradle build fix: `rewind build check --seeds 10 ...` (`failed == 0`, `output_variants <= 1`).
6. **Canonical asset rule**: Edit `skills/*/SKILL.md` and `plugins/copilot/com.github.copilot/agents/rewind.agent.md` only, then run `./scripts/sync_plugin_assets.sh`.
