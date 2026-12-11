# Rewind (`rewind` — Unified CLI for JVM, Gradle & Python)

Deterministic concurrency testing, virtual-clock simulation, exact SHA-256 `eventHash` replay, deciding-step analysis, and step-level schedule forking for **Java/JVM/Gradle** and **Python/`uv`** — driven from one self-teaching `rewind` binary (`rewindjvm` and `rewindpy` remain available for direct use).

---

## 1. Quickstart (`rewind` Single Entry Point)

Follow the 4-step workflow and the copy-pasteable `next:` pointers emitted by every command:

```bash
# 1. Triage a failed Gradle build or test suite (`failure-report.json` or JUnit XML)
rewind diagnose --dir .

# 2. Search N schedules (auto-detects Python or JVM; or use `rewind jvm` / `rewind py`)
rewind check --seeds 50 -- tests/test_counter.py::test_counter_buggy
rewind check --runtime jvm --cp build/classes/java/test --junit --seeds 50 -- com.example.MyTest#myTest

# 3. Inspect threads, held locks, blocked/sleeping state at `decidingStep`
rewind where <RUN_ID> --step <STEP>

# 4. Verify SHA-256 `eventHash` replay parity or fork from `<STEP>`
rewind replay <RUN_ID>
rewind fork <RUN_ID> <STEP> --seed 1
```

Other unified commands:
```bash
rewind events <RUN_ID> --from 30 --to 45 --tid T1     # Filtered event slice
rewind ls                                            # List runs across .rewind-rt/runs & .rewind/runs
rewind check-build --dir . --seeds 10 -- :a:t1 :b:t2 # Level 2 Gradle task-order shuffling
rewind install-gradle                                # Extract Gradle JARs & init scripts to ~/.rewind
rewind install-skills                                # Interactive human-only plugin/skill installer
```

---

## 2. Install the CLIs & Gradle Init Script

**One-liner (installs `rewind`, `rewindjvm`, `rewindpy`, `rewind-mcp`, the JVM agent jar, and the Gradle plugin + init script into `~/.rewind`):**

```bash
curl -fsSL https://raw.githubusercontent.com/uhvesta/rewind/main/install.sh | bash
source ~/.rewind/env.sh
```

*(Pass `--with-plugins` via `bash -s -- --with-plugins` to also install plugins for any detected Claude Code / Copilot CLI / Antigravity installations.)*

Or install the unified Rust CLI (or individual binaries) with Cargo:

```bash
cargo install --git https://github.com/uhvesta/rewind.git rewind-cli
# Or install individual binaries:
cargo install --git https://github.com/uhvesta/rewind.git rewind-cli rewindjvm-cli rewindpy-cli rewind-mcp
```

---

## 3. Install the Agent Plugins

From an interactive human terminal, run `rewind install-skills` (alias `rewind install-plugin`) to install the full Rewind plugin bundle (MCP config, rules/agent, and skills) for Antigravity, GitHub Copilot CLI, and Claude Code:

```bash
rewind install-skills                # Interactive terminal prompt (supports --target all|copilot|claude|antigravity)
rewind uninstall-plugin              # Cleanly removes only Rewind plugin directories
```

Or with `rewind-mcp`, `rewindjvm`, and `rewindpy` on your `PATH`, install via each CLI's marketplace:

**Claude Code:**
```bash
claude plugin marketplace add uhvesta/rewind
claude plugin install rewind@rewind
```

**GitHub Copilot CLI:**
```bash
copilot plugin marketplace add uhvesta/rewind
copilot plugin install rewind@rewind
```

**Antigravity:**
```bash
agy plugin link rewind https://github.com/uhvesta/rewind.git
agy plugin install rewind@rewind
# Or from a local checkout:
agy plugin install /path/to/rewind/.agents/plugins/rewind
```

To test from a local checkout without installing:
```bash
claude --plugin-dir .
copilot --plugin-dir .
```

---

## 4. Usage & Project Integration

### Core CLI Workflow

Use `rewind` (auto-detecting Python vs JVM, or explicit `rewind jvm ...` / `rewind py ...`), or call `rewindjvm` / `rewindpy` directly:

```bash
# Search N schedules (PCT depth=3 default) and pinpoint the deciding step
rewind check --cp <classpath> --junit --seeds 200 -- com.example.MyTest#myTest
rewind check --seeds 200 -- tests/test_cache.py::test_race

# Inspect thread/lock state at deciding step
rewind where <RUN_ID> --step <STEP>

# Deterministically replay a failing run (exit 0 = identical eventHash, exit 2 = divergence)
rewind replay <RUN_ID>

# Fork right before the deciding step under a new seed
rewind fork <RUN_ID> <STEP> --seed 1

# Inspect recorded events or list runs
rewind events <RUN_ID> --from 30 --to 45
rewind ls
```

### Add to a Gradle Project

**Option A — Zero-edit init script (works on any external Gradle 8/9 build after `install.sh`):**

```bash
# Run Level 2 deterministic task-order shuffling across subprojects
./gradlew -I ~/.rewind/gradle/rewind-init.gradle.kts build --rerun-tasks --no-build-cache -Prewind.taskOrderSeed=42

# Run Level 1 single-test concurrency check
./gradlew -I ~/.rewind/gradle/rewind-init.gradle.kts rewindCheck -Prewind.test=com.example.MyTest#myTest -Prewind.seeds=200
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

For zero-overhead failure capture on every Gradle build, apply `id("dev.rewind.diagnose")` (writes `build/reports/rewind/failure-report.json` on failure); call the `rewind_gradle_diagnose` MCP tool first to triage either `failure-report.json` or plain JUnit `TEST-*.xml` into `rewind_check` / `rewind_gradle_check_build` next actions.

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

## Reproducible Builds & Tests (Gradle Plugin)

Enable everyday reproducible builds and tests with automatic random 63-bit seed recording and a one-line reproducer command on any failure:

```kotlin
// build.gradle.kts (or pass `-I ~/.rewind/gradle/rewind-init.gradle.kts -Prewind.tier=fast`)
plugins {
    id("dev.rewind.jvm")
}
rewind { tier.set("fast") }
```

| Tier | Enables | Expected Overhead | When to Use |
|---|---|---|---|
| `fast` | `granularity="sync"`, `reuseForks=true`, `preserveCache=true`, `autoSeed=true`, `recordEvents="onFailure"` | Low (sync-point scheduling, cached builds, reused test JVMs) | Everyday local builds & PR CI with instant seed reproducers |
| `balanced` | `granularity="full"`, `reuseForks=true`, `preserveCache=false`, `autoSeed=true`, `recordEvents="onFailure"` | Medium (bytecode-level preemption, reused test JVMs) | Nightly / pre-merge concurrency & task-order checks |
| `comprehensive` | `granularity="full"`, `reuseForks=false`, `preserveCache=false`, `autoSeed=false`, `recordEvents="always"` | High (fresh JVM per test, full event logs, uncached tasks) | Deep race hunting, `rewindCheck`, and exact `replay` / `fork` debugging |

---

## Cross-Host Portability

For a given `(seed, inputsHash)`, Rewind guarantees an **identical `eventHash`** across machines by normalizing host-dependent runtime parameters:

- **Fixed virtual host defaults**: `virtualCpus = 4` (`Runtime.availableProcessors()`, `ForkJoinPool.commonPool()`), `timezone = "UTC"` (`TZ`, `-Duser.timezone`, `ZoneId.systemDefault()`, `TimeZone.getDefault()`, `Clock.systemDefaultZone()`), and `locale = "ROOT"` / `"C"` (`LC_ALL`, `-Duser.language`, `-Duser.country`, `Locale.getDefault()`).
- **Recorded & hashed**: `virtualCpus`, `timezone`, and `locale` are recorded in each run's `run.json` and hashed into `inputsHash`, so matching `(seed, inputsHash)` pairs share identical virtual host parameters.
- **Cross-host `replay`**: Running `rewindjvm replay <RUN_ID>` or `rewindpy replay <RUN_ID>` against a copied `.rewind/runs/<RUN_ID>` / `.rewind-rt/runs/<RUN_ID>` directory reproduces the exact schedule and `eventHash` on another host.
- **Limits**: Portability requires the same runtime version (JDK / Python) and identical dependency lockfile / classpath bytes (`uv.lock` / jars & classes); uninstrumented host syscalls or external network/filesystem I/O remain outside the deterministic boundary.

---

## Layering & Composing

Every layer is independently usable and communicates through stable, versioned contracts — adopt only the pieces you need or build your own abstractions on top:

| Layer | Components | Depends On | Public Contract |
|---|---|---|---|
| **0. Failure Capture** | `dev.rewind.diagnose` (`java/rewind-diagnose-plugin`, 36 KB) | Nothing (0% pass overhead) | `build/reports/rewind/failure-report.json` (`rewind-diagnose/v1`) |
| **1. Runtime & CLI** | `rewind-core`, `rewindjvm`, `rewindpy`, `rewind-agent-all.jar`, `rewindpy.RewindSession` | Nothing (works with Make, Maven, Bazel, Gradle, Poetry, raw scripts) | `rewind-rt/v1` (`run.json`, `schedule.bin`, `events.jsonl`) + `--json` CLI + Rust `WorkerBackend` trait |
| **2. Gradle Plugin** | `dev.rewind.jvm` (`java/rewind-gradle-plugin`) | Layer 1 (zero coupling to `dev.rewind.diagnose`) | Language-agnostic Level 2 `rewindTaskOrder` / `rewindCheckBuild` + Level 1 `rewindCheck` |
| **3. Agentic Adapter** | `rewind-mcp` + Antigravity / Claude / Copilot plugins | Layers 0–1 contracts (with JUnit XML fallback) | MCP stdio JSON-RPC (`rewind_gradle_diagnose`, `rewind_check`, `rewind_where`, ...) |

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
- [benchmarks/probe_suite.py](benchmarks/probe_suite.py) — 10-probe regression suite (Python, JVM & stale-jar harness): `python3 benchmarks/probe_suite.py --suite all --jobs 2`
- [benchmarks/idoft_benchmark.py](benchmarks/idoft_benchmark.py) — External IDoFT/Luo et al./Gruber et al. corpus & clean-run benchmark: `python3 benchmarks/idoft_benchmark.py --lang all --native-runs 30 --rewind-seeds 50 --jobs 2`
