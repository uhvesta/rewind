# rewindjvm / rewindpy

Deterministic concurrency testing, virtual-clock simulation, exact `eventHash` replay, deciding-step analysis, and step-level schedule forking for **JVM** (`rewindjvm`) and **Python** (`rewindpy`).

---

## Installation

### 1. Rust CLIs & MCP Server (`rewindjvm`, `rewindpy`, `rewind-mcp`)

```bash
# Install directly from GitHub onto PATH (~/.cargo/bin)
cargo install --git https://github.com/uhvesta/rewind.git rewindjvm-cli rewindpy-cli rewind-mcp

# Or from a local clone (also builds the JVM agent jar + Gradle plugin)
./scripts/build_all.sh
cargo install --path crates/rewindjvm-cli --path crates/rewindpy-cli --path crates/rewind-mcp
```

### 2. Python Runtime (`uv`) & JVM Agent

```bash
# Add rewindpy to a uv project
uv add --dev "git+https://github.com/uhvesta/rewind.git#subdirectory=python"

# Build the JVM agent fat jar & Gradle plugin (java/rewind-agent/build/libs/rewind-agent-all.jar)
(cd java && ./gradlew build shadowJar)
```

### 3. Agent Plugins (Claude Code, GitHub Copilot CLI, Antigravity)

Ensure `rewind-mcp`, `rewindjvm`, and `rewindpy` are on your `PATH` (via `cargo install` above), then install the plugin for your CLI:

- **Claude Code**:
  ```bash
  claude plugin marketplace add https://github.com/uhvesta/rewind.git
  claude plugin install rewind@rewind-local
  # Or load directly from a local clone:
  claude --plugin-dir /path/to/rewind
  ```
- **GitHub Copilot CLI**:
  ```bash
  copilot plugin install /path/to/rewind/plugins/copilot
  # Or test directly for a single session:
  copilot --plugin-dir /path/to/rewind/plugins/copilot
  ```
- **Antigravity**:
  ```bash
  # Automatically discovered when `.agents/plugins/rewind/` is present in a workspace,
  # or install globally from a local clone:
  agy plugin install /path/to/rewind/.agents/plugins/rewind
  ```

---

## Architecture Overview

Rewind isolates concurrency non-determinism across multi-threaded tests by controlling thread scheduling, synchronization primitives, random number generators, and virtual time under a single cooperative scheduler token:

- **Rust Core & CLIs (`crates/`)**:
  - [`crates/rewind-core`](crates/rewind-core): Canonical JSONL event schema & SHA-256 `eventHash` computation, LEB128 binary schedule encoding (`schedule.bin`), SplitMix64 PRNG, PCT (`--strategy pct`) & random (`--strategy random`) schedulers, parallel check runner, deciding-step binary-search analyzer (`decidingStep`, `decidingRange`, `firstDivergence`), and run store (`.rewind/`).
  - [`crates/rewind-cli-common`](crates/rewind-cli-common): Shared CLI subcommand definitions (`check`, `replay`, `fork`, `events`, `ls`), JUnit XML output, and human/JSON reporting.
  - [`crates/rewindpy-cli`](crates/rewindpy-cli) (`rewindpy`): Python worker orchestration (`PYTHONHASHSEED`, venv/interpreter discovery, `pyproject.toml` `[tool.rewindpy]` config).
  - [`crates/rewindjvm-cli`](crates/rewindjvm-cli) (`rewindjvm`): JVM worker orchestration (`-javaagent:rewind-agent-all.jar`, classpath & JDK discovery, `--junit` mode).
- **Python Runtime (`python/src/rewindpy`)**:
  - `sys.settrace` / `sys.monitoring` cooperative preemption (`--preempt-on line` / `instruction`), deterministic virtual clock (`time.sleep`, `monotonic`, `time`), patched `threading` primitives (`Thread`, `Lock`, `RLock`, `Condition`, `Event`, `Semaphore`, `Barrier`), `queue.Queue`, deterministic `random` / `PYTHONHASHSEED`, and pytest11 plugin (`--rewind`).
- **JVM Agent & Gradle Plugin (`java/`)**:
  - `java/rewind-agent`: ASM bytecode instrumentation (`-javaagent:rewind-agent-all.jar`) intercepting field accesses, monitors (`synchronized`), `java.util.concurrent` locks/primitives, `Thread.sleep` / `Object.wait` / `LockSupport.park` virtual clock, `Random` / `ThreadLocalRandom`, and JUnit 5 runner (`dev.rewind.agent.RewindRunner`).
  - `java/rewind-gradle-plugin` (`dev.rewind.jvm`):
    - **Level 1**: `rewindCheck`, `rewindReplay`, `rewindFork` tasks with HTML report generation (`build/reports/rewind/`).
    - **Level 2**: `rewindTaskOrder` & `RewindTaskOrderService` for deterministic seed-shuffled topological Gradle task execution across multi-project builds.
- **Bazel 9 Bzlmod Rules (`bazel/rules_rewind`)**:
  - `rewind_java_test`, `rewind_java_binary`, `rewind_py_test`, `rewind_py_binary` macros with `--config=rewind` toggle (`@rules_rewind//rewind/config:enabled=true`) and automatic shard seed offsetting (`TEST_SHARD_INDEX`).

---

## Quickstart

### 1. Build All Artifacts

```bash
./scripts/build_all.sh
```

Produces:
- `target/release/rewindjvm`
- `target/release/rewindpy`
- `target/release/rewind-mcp`
- `java/rewind-agent/build/libs/rewind-agent-all.jar`

Run Rust workspace unit tests:

```bash
cargo test --workspace
```

### 2. Python + `uv` (`examples/py-uv-project`)

```bash
cd examples/py-uv-project

# Run 200 PCT schedules in parallel across 4 workers
../../target/release/rewindpy check --seeds 200 --jobs 4 tests/test_counter.py::test_counter_buggy

# Replay the failing run and verify identical SHA-256 eventHash
../../target/release/rewindpy replay <RUN_ID>

# Fork right before the deciding step to obtain a passing schedule
../../target/release/rewindpy fork <RUN_ID> <DECIDING_STEP_MINUS_1> --seed 1

# Or run directly via pytest plugin
uv run pytest --rewind --rewind-seeds=20 tests/test_counter.py -k fixed
```

### 3. Gradle (`examples/jvm-gradle-project`)

```bash
cd examples/jvm-gradle-project

# Standard JUnit suite (excludes @Tag("buggy") by default)
./gradlew test

# Level 1: Run rewindCheck across compiled tests (includes HTML report)
./gradlew rewindCheck
./gradlew rewindCheck -Prewind.target=dev.rewind.examples.CounterTest#counterBuggy -Prewind.includeBuggy=true
./gradlew rewindReplay -Prewind.runId=<RUN_ID>
./gradlew rewindFork -Prewind.runId=<RUN_ID> -Prewind.from=<STEP> -Prewind.seed=0

# Level 2: Deterministic seed-shuffled topological task ordering across subprojects
./gradlew rewindTaskOrder -Prewind.taskOrderSeed=42
./gradlew :subproject-a:produceSharedArtifact :subproject-b:consumeSharedArtifact --rerun-tasks -Prewind.taskOrderSeed=2

# Search across multiple task-order seeds for flaky build dependencies (writes build/reports/rewind/build-flakiness.json)
./gradlew rewindCheckBuild -Prewind.buildTasks=:subproject-a:produceSharedArtifact,:subproject-b:consumeSharedArtifact -Prewind.seeds=8
./gradlew rewindCheckBuild -Prewind.buildTasks=:subproject-a:produceSharedArtifact,:subproject-b:consumeSharedArtifactFixed -Prewind.seeds=8
```

Or invoke `rewindjvm` directly against compiled test classes + JUnit 5 classpath:

```bash
../../target/release/rewindjvm check --cp "<CLASSES_AND_JUNIT_CP>" --junit --seeds 200 --jobs 4 dev.rewind.examples.CounterTest#counterBuggy
```

### 4. Bazel 9 (`examples/bazel-project`)

```bash
cd examples/bazel-project

# Standard uninstrumented Bazel run
bazel test //py:counter_test //java/dev/rewind/examples:counter_test

# Enable deterministic rewind instrumentation via --config=rewind
bazel test --config=rewind //py:counter_test //java/dev/rewind/examples:counter_test
```

---

## Agent & MCP Integration

Rewind ships a single Rust MCP stdio server binary ([`crates/rewind-mcp`](crates/rewind-mcp) -> `target/release/rewind-mcp`) paired with synced skills and rules for **Antigravity**, **Claude Code**, and **GitHub Copilot CLI**.

### `rewind-mcp` Server (7 Tools, Stdio JSON-RPC 2.0)

`rewind-mcp` implements MCP JSON-RPC 2.0 (`2025-03-26` / `2024-11-05`) over stdio with compact JSON payloads, `runtime: "auto"` inference, and automatic multi-store lookup across both `.rewind-rt/runs` (CLI) and `.rewind/runs` (Gradle `rewindCheck`):

| Tool | Purpose |
| --- | --- |
| `rewind_check` | Run `PCT` or `random` schedules (`runtime: "auto"` infers `python` or `jvm`) and return `firstFailure`, `decidingStep`, `firstDivergence`, and `passingForkRunId`. |
| `rewind_where` | Reconstruct thread states (`runnable`/`blocked`/`sleeping`/`finished`), `held_resources`, `waiting_on`, `event_at_step`, and `surrounding_events` at `step` (defaults to `failure.step`). |
| `rewind_events` | Query bounded, filtered slices of `events.jsonl` (`from`, `to`, `thread`, `kind`, `limit` default 50 / max 200). |
| `rewind_replay` | Deterministically replay a recorded `run_id` (`runtime` auto-inferred from `run.json`) and verify byte-exact SHA-256 `eventHash` parity. |
| `rewind_fork` | Replay identically through `step`, then explore a new `seed`/`strategy` from `step + 1` onward. |
| `rewind_ls` | List runs across `.rewind-rt/runs` and `.rewind/runs` newest-first with optional `status`/`target` filters. |
| `rewind_gradle_check_build` | Permute Gradle task execution order (`-Prewind.taskOrderSeed=<seed>`) and hash `output_files` across seeds to pinpoint `conflicting_task_pairs` (supports `stop_on_conflict`). |

### Supported Agent Ecosystems

- **Antigravity** ([`.agents/plugins/rewind/`](.agents/plugins/rewind/plugin.json)):
  - Includes [`plugin.json`](.agents/plugins/rewind/plugin.json), [`mcp_config.json`](.agents/plugins/rewind/mcp_config.json), [`rules/AGENTS.md`](.agents/plugins/rewind/rules/AGENTS.md), and synced skills under [`.agents/plugins/rewind/skills/`](.agents/plugins/rewind/skills/rewind-debug/SKILL.md).
  - Validate with: `agy plugin validate .agents/plugins/rewind`
- **Claude Code** ([`.claude-plugin/plugin.json`](.claude-plugin/plugin.json), [`.mcp.json`](.mcp.json), [`CLAUDE.md`](CLAUDE.md), [`skills/`](skills/rewind-debug/SKILL.md)):
  - Uses root [`.mcp.json`](.mcp.json) (`"type": "stdio"`, `"command": "rewind-mcp"`) and canonical [`skills/`](skills/rewind-debug/SKILL.md).
  - Validate with: `claude plugin validate .`
- **GitHub Copilot CLI** ([`plugins/copilot/`](plugins/copilot/plugin.json), [`.github/copilot-instructions.md`](.github/copilot-instructions.md), [`.github/agents/rewind.agent.md`](.github/agents/rewind.agent.md)):
  - Install plugin bundle: `copilot plugin install ./plugins/copilot`
  - Workspace auto-discovery uses [`.github/copilot-instructions.md`](.github/copilot-instructions.md), [`.github/agents/rewind.agent.md`](.github/agents/rewind.agent.md), and synced [`.github/skills/`](.github/skills/rewind-debug/SKILL.md).

Verify canonical skill & agent parity across all three ecosystems:

```bash
./scripts/sync_plugin_assets.sh --check
```

---

## CLI Reference

Both `rewindpy` and `rewindjvm` share the same subcommand surface:

| Command | Usage | Description |
| --- | --- | --- |
| `check` | `rewind{py,jvm} check [OPTIONS] [TARGET]...` | Run `--seeds N` deterministic schedules (`--strategy pct\|random`, `--depth D`, `--jobs J`, `--timeout-virtual 30s`, `--keep-passing K`, `--junit-xml PATH`, `--json`, `--no-analyze`). Exits `0` if all pass, `1` if any schedule fails. |
| `replay` | `rewind{py,jvm} replay [OPTIONS] <RUN_ID>` | Replay a recorded run from `schedule.bin` and verify exact `eventHash` parity. Prints `identical: <N> events over <M> steps (run <id>, sha256:...)` on match (exit `0`) or divergence details (exit `2`). |
| `fork` | `rewind{py,jvm} fork [OPTIONS] <RUN_ID> [STEP]` | Deterministically replay parent `schedule.bin` through `STEP` (or `--from <STEP>`), then switch to `--seed <S>` (`--strategy`, `--depth`) from `STEP + 1` onward. |
| `events` | `rewind{py,jvm} events [OPTIONS] <RUN_ID>` | Inspect recorded canonical events (`--from`, `--to`, `--thread`, `--kind`, `--json`). |
| `ls` | `rewind{py,jvm} ls [OPTIONS]` | List recorded runs in `--store` (`--status`, `--target`, `--limit`, `--json`). |

Common runtime flags:
- `rewindpy`: `--python <PATH>`, `--runner <auto|pytest|script>`, `--preempt-on <line|instruction>`
- `rewindjvm`: `--cp <CLASSPATH>`, `--agent-jar <PATH>`, `--junit`, `--jvm-arg <ARG>`
- Store override: `--store <PATH>` (defaults to `.rewind/` in working directory)

---

## Measured Overhead Benchmarks

Measured on Apple Silicon (macOS) using `target/release/rewindpy` and `target/release/rewindjvm` with fresh temporary `--store` directories:

### Post-Optimization 50-Seed Batch Throughput (`--seeds 50 --jobs 4`)

| Runtime | 50 Seeds Fixed (Pass) | 50 Seeds Buggy + Deciding-Step Analysis |
| --- | ---: | ---: |
| **Python** (`rewindpy`, `test_counter`) | **417 ms** (8.3 ms / seed) | **1.16 s** |
| **JVM** (`rewindjvm --junit`, `CounterTest`) | **1.29 s** (25.8 ms / seed) | **3.92 s** |

### Single-Schedule vs. Uninstrumented Baseline (Median of 3 Runs)

#### Python (`examples/py-uv-project`, Python 3.13.18)

Baseline: `uv run pytest -q tests/test_<name>.py -k fixed` vs `target/release/rewindpy check`.

| Example | Uninstrumented `uv run pytest` (ms) | `rewindpy --seeds 1` (ms) | 1-seed / Uninst |
| --- | ---: | ---: | ---: |
| `counter` (`test_counter_fixed`) | 159.6 | 74.3 | 0.47x |
| `cache` (`test_cache_fixed`) | 157.7 | 72.6 | 0.46x |
| `transfer` (`test_transfer_fixed`) | 156.9 | 74.3 | 0.47x |
| `timeout` (`test_timeout_fixed`) | 264.8 | 78.0 | **0.29x (3.40x faster)** |
| `shuffle` (`test_shuffle_fixed`) | 176.5 | 75.9 | 0.43x |

> Note: `rewindpy` spawns `.venv/bin/python -m rewindpy.worker` directly without `uv` CLI + pytest collection startup overhead (~157 ms). On `timeout`, virtual-clock jumping eliminates the real 90 ms `time.sleep(0.09)`, making `rewindpy --seeds 1` **3.40x faster** than uninstrumented `uv run pytest` (78.0 ms vs 264.8 ms).

#### JVM (`examples/jvm-gradle-project`, JDK 17.0.5 + JUnit 5.11.3)

Baseline: uninstrumented `java` + JUnit 5 `LauncherFactory` vs `target/release/rewindjvm check --junit`.

| Example | Uninstrumented `java` JUnit (ms) | `rewindjvm --seeds 1` (ms) | 1-seed / Uninst |
| --- | ---: | ---: | ---: |
| `counter` (`CounterTest#counterFixed`) | 203.1 | 196.8 | 0.97x |
| `cache` (`CacheTest#cacheFixed`) | 193.8 | 184.5 | 0.95x |
| `transfer` (`TransferTest#transferFixed`) | 193.3 | 196.1 | 1.01x |
| `timeout` (`TimeoutTest#timeoutFixed`) | 285.4 | 183.8 | **0.64x (1.55x faster)** |
| `shuffle` (`ShuffleTest#shuffleFixed`) | 181.6 | 170.1 | 0.94x |

> Note: On `TimeoutTest#timeoutFixed`, `rewindjvm` jumps the 90 ms `Thread.sleep(90)` in virtual time, achieving a **1.55x speedup** on a single run (183.8 ms vs 285.4 ms).

---

## Verified Acceptance Test Results

All acceptance checks were verified with `target/release/rewindpy` and `target/release/rewindjvm` using fresh temporary `--store` directories:

### Buggy Examples (200 PCT seeds `--jobs 4`, 20/20 Replay Parity, Fork at `decidingStep - 1`)

#### Python (`rewindpy`)

| Target | Passed / Failed (200 seeds) | First Failure Run | Failure Kind | Deciding Step | Replay 20/20 `eventHash` | Fork at `decidingStep - 1` |
| --- | --- | --- | --- | ---: | --- | --- |
| `test_counter.py::test_counter_buggy` | 174 / 26 | `b705fb77` (seed 12) | `assertion` (`expected 30, got 21`) | **39** | `sha256:28eee96f...` (20/20 identical) | `@38` passed on `seed=1` (`5ea508a3`) |
| `test_cache.py::test_cache_buggy` | 178 / 22 | `e66aea3d` (seed 0) | `assertion` (duplicate `k3`) | **36** | `sha256:810c9e80...` (20/20 identical) | `@35` passed on `seed=0` (`2ffe48ce`) |
| `test_transfer.py::test_transfer_buggy` | 157 / 43 | `559b572b` (seed 0) | `deadlock` (`T1`/`T2` cycle) | **31** | `sha256:3034c29c...` (20/20 identical) | `@30` passed on `seed=0` (`27f0cff2`) |
| `test_timeout.py::test_timeout_buggy` | 176 / 24 | `72bbd612` (seed 34) | `assertion` (worker timed out, `vtime=108.2ms`) | **9** | `sha256:620e3378...` (20/20 identical) | `@8` passed on `seed=0` (`f315cc89`) |
| `test_shuffle.py::test_shuffle_buggy` | 156 / 44 | `f20431db` (seed 2) | `assertion` (shuffled order) | **3** | `sha256:59409c5b...` (20/20 identical) | `@2` passed on `seed=0` (`2ffbaa64`) |

#### JVM (`rewindjvm --junit`)

| Target | Passed / Failed (200 seeds) | First Failure Run | Failure Kind | Deciding Step | Replay 20/20 `eventHash` | Fork at `decidingStep - 1` |
| --- | --- | --- | --- | ---: | --- | --- |
| `CounterTest#counterBuggy` | 170 / 30 | `d5d1ea09` (seed 2) | `assertion` (`expected 20, got 10`) | **35** | `sha256:b8c9c1fe...` (20/20 identical) | `@34` passed on `seed=0` (`f9d1dbaa`) |
| `CacheTest#cacheBuggy` | 193 / 7 | `c837925f` (seed 48) | `assertion` (`expected 1, got 2`) | **21** | `sha256:6fcac304...` (20/20 identical) | `@20` passed on `seed=0` (`38cd7ba5`) |
| `TransferTest#transferBuggy` | 198 / 2 | `e7eb2393` (seed 39) | `deadlock` (`T1`/`T2` cycle) | **24** | `sha256:8f5ca458...` (20/20 identical) | `@23` passed on `seed=0` (`60754483`) |
| `TimeoutTest#timeoutBuggy` | 151 / 49 | `4650b428` (seed 1) | `assertion` (`vtime=106.5ms`) | **8** | `sha256:fd4253ac...` (20/20 identical) | `@7` passed on `seed=4` (`ea8d30af`) |
| `ShuffleTest#shuffleBuggy` | 29 / 171 | `f8e6e30a` (seed 0) | `assertion` (`expected 1, got 6`) | **2** | `sha256:12a6ba46...` (20/20 identical) | `@1` passed on `seed=13` (`6a21eef4`) |

### Fixed Examples (200 PCT seeds `--jobs 4`)

- **Python (`rewindpy check --seeds 200 --jobs 4`)**: `test_counter_fixed`, `test_cache_fixed`, `test_transfer_fixed`, `test_timeout_fixed`, `test_shuffle_fixed` — **all 5 passed 200/200 schedules (exit 0)**.
- **JVM (`rewindjvm check --seeds 200 --jobs 4 --junit`)**: `CounterTest#counterFixed`, `CacheTest#cacheFixed`, `TransferTest#transferFixed`, `TimeoutTest#timeoutFixed`, `ShuffleTest#shuffleFixed` — **all 5 passed 200/200 schedules (exit 0)**.
