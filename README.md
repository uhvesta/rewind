# Rewind (`rewindjvm` / `rewindpy`)

Deterministic concurrency testing, virtual-clock simulation, exact SHA-256 `eventHash` replay, deciding-step analysis, and step-level schedule forking for **Java/JVM/Gradle** and **Python/`uv`**.

---

## 1. Install the CLIs

```bash
# Install Rust CLIs + MCP server onto PATH (~/.cargo/bin)
cargo install --git https://github.com/uhvesta/rewind.git rewindjvm-cli rewindpy-cli rewind-mcp
```

Or from a local clone (also builds the JVM agent jar and Gradle plugin):

```bash
./scripts/build_all.sh
cargo install --path crates/rewindjvm-cli --path crates/rewindpy-cli --path crates/rewind-mcp
```

For JVM projects, build the agent jar (`java/rewind-agent/build/libs/rewind-agent-all.jar`) and point `REWIND_AGENT_JAR` to it (or let the Gradle plugin bundle it automatically):

```bash
(cd java && ./gradlew build shadowJar)
```

---

## 2. Install the Agent Plugins

With `rewind-mcp`, `rewindjvm`, and `rewindpy` on your `PATH`, install the plugin for your coding agent (exposes `rewind_check`, `rewind_where`, `rewind_events`, `rewind_replay`, `rewind_fork`, `rewind_ls`, and `rewind_gradle_check_build` + skills):

- **Claude Code**
  ```bash
  claude plugin marketplace add https://github.com/uhvesta/rewind.git
  claude plugin install rewind@rewind-local
  # Or from a local clone:
  claude --plugin-dir /path/to/rewind
  ```
- **GitHub Copilot CLI**
  ```bash
  copilot plugin install /path/to/rewind/plugins/copilot
  # Or for a single session:
  copilot --plugin-dir /path/to/rewind/plugins/copilot
  ```
- **Antigravity**
  ```bash
  agy plugin install /path/to/rewind/.agents/plugins/rewind
  # Automatically discovered when `.agents/plugins/rewind/` is present in a workspace.
  ```

---

## 3. Usage & Project Integration

### Core CLI Workflow

Both `rewindjvm` (`Class#method`) and `rewindpy` (`path/to/test.py::test_name`) share the same 5 commands:

```bash
# Search N schedules (PCT depth=3 default) and pinpoint the deciding step
rewindjvm check --cp <classpath> --junit --seeds 200 com.example.MyTest#myTest
rewindpy  check --seeds 200 tests/test_cache.py::test_race

# Deterministically replay a failing run (exit 0 = identical eventHash, exit 2 = divergence)
rewindjvm replay <RUN_ID>

# Fork right before the deciding step under a new seed
rewindjvm fork <RUN_ID> <STEP> --seed 1

# Inspect recorded events or list runs
rewindjvm events <RUN_ID> --from 30 --to 45
rewindjvm ls
```

### Add to a Gradle Project

**Option A — Zero-edit init script (works on any external Gradle 8/9 build):**

```bash
# Run Level 2 deterministic task-order shuffling across subprojects
./gradlew build --rerun-tasks --no-build-cache \
  -I /path/to/rewind/java/rewind-gradle-plugin/src/main/resources/rewind-init.gradle.kts \
  -Drewind.pluginJar=/path/to/rewind/java/rewind-gradle-plugin/build/libs/rewind-gradle-plugin-0.1.0.jar \
  -Prewind.taskOrderSeed=42

# Run Level 1 single-test concurrency check
./gradlew rewindCheck -Prewind.test=com.example.MyTest#myTest -Prewind.seeds=200 \
  -I /path/to/rewind/java/rewind-gradle-plugin/src/main/resources/rewind-init.gradle.kts \
  -Drewind.pluginJar=/path/to/rewind/java/rewind-gradle-plugin/build/libs/rewind-gradle-plugin-0.1.0.jar
```

**Option B — Apply the `dev.rewind.jvm` plugin in your build:**

```kotlin
// settings.gradle.kts
pluginManagement { includeBuild("/path/to/rewind/java") }

// build.gradle.kts
plugins { id("dev.rewind.jvm") }
```

Then run:

```bash
./gradlew test -Prewind.enabled=true                                                    # Instrumented JUnit 5 test task
./gradlew rewindCheck -Prewind.test=com.example.MyTest#myTest -Prewind.seeds=200        # Multi-seed check + HTML report
./gradlew rewindReplay -Prewind.runId=<RUN_ID>                                          # Replay a failure
./gradlew rewindFork -Prewind.runId=<RUN_ID> -Prewind.from=<STEP> -Prewind.seed=1       # Fork at step
./gradlew rewindCheckBuild -Prewind.buildTasks=:app:taskA,:app:taskB -Prewind.seeds=10  # Find flaky task-order dependencies
```

### Add to a `uv` / Python Project (CPython 3.12+ with GIL)

```bash
uv add --dev "git+https://github.com/uhvesta/rewind.git#subdirectory=python"
```

Run via `rewindpy` CLI or the built-in `pytest11` plugin:

```bash
rewindpy check --seeds 200 tests/test_counter.py::test_counter_buggy
uv run pytest --rewind --rewind-seeds=200 tests/test_counter.py
```

Optional `[tool.rewindpy]` config in `pyproject.toml`:

```toml
[tool.rewindpy]
seeds = 200
strategy = "pct"
depth = 3
```

### Add to a Bazel 9 Project (Bzlmod)

Reference `bazel/rules_rewind` in `MODULE.bazel` and wrap targets with `rewind_java_test`, `rewind_java_binary`, `rewind_py_test`, or `rewind_py_binary` (see [examples/bazel-project](examples/bazel-project)):

```bash
bazel test --config=rewind //...
```

---

## Performance (10-Core Apple Silicon, 50 Schedules)

| Target | 50 Schedules (Fixed) | 50 Schedules (Buggy + Deciding-Step Search) | Virtual-Clock Speedup (`timeout`) |
|---|---:|---:|---:|
| `rewindpy` (Python 3.13) | `417 ms` | `1.16 s` | **3.40x** |
| `rewindjvm` (Fresh JVM / seed) | `1.29 s` | `3.92 s` | **1.55x** |

## Development & Examples

- [examples/jvm-gradle-project](examples/jvm-gradle-project) — Gradle 8.12 project (Counter, Cache, Transfer deadlock, Timeout jitter, Shuffle, Level 2 flaky build)
- [examples/py-uv-project](examples/py-uv-project) — `uv` + `pytest` project (all 5 examples + concurrency primitive stress suite)
- [examples/bazel-project](examples/bazel-project) — Bazel 9 Bzlmod project
- Run all Rust tests: `cargo test --workspace`
- Verify plugin parity: `./scripts/sync_plugin_assets.sh --check`
