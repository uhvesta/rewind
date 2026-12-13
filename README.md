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
rewind install-gradle --always-on                    # Enable failure-only always-on Gradle profiling
rewind repro --last                                  # Reproduce & localize the latest failure capsule
rewind unleash --dir . --out unleash.json  # Hunt compiled JVM tests for flakes (exit 1 = found, 2 = inconclusive)
rewind install-skills                                # Interactive human-only plugin/skill installer
```

---

## 2. Always-On Low-Overhead Profiling & Capsule Reproduction

If you don't want deterministic scheduling active during everyday builds or CI, you can enable **observability-only, failure-only profiling** for Gradle and pytest (always-on Maven capture needs the Rewind Maven extension, which is not shipped yet; see below). Passing builds incur minimal overhead and write **zero files to disk** (all traces stay in an in-memory ring buffer and are discarded on pass). Whenever a task or test fails, Rewind flushes a self-contained failure capsule (`build/reports/rewind/capsule-v1.json`) capturing the exact launch spec, environment/classpath hashes, and lightweight trace so you can deterministically reproduce and localize the failure later.

### Step 1: Turn on minimal-overhead profiling (Gradle, pytest)

```bash
# Install failure-only always-on profiling (zero disk writes on pass)
rewind install-gradle --always-on                      # ~/.gradle/init.d/ (default: tier0)
rewind install-pytest --always-on                      # pytest plugin hook
# Maven: the Rewind Maven extension (dev.rewind:rewind-maven-extension) is not shipped yet, so
# `rewind install-maven --always-on` refuses and writes nothing unless that jar is already in your
# local Maven repository. For Maven today: `rewind check` from the project root after
# `mvn test-compile`, or `rewind import-failure --input target/surefire-reports/TEST-<Class>.xml`.

# Inspect status or cleanly remove
rewind install-gradle --status                         # Also --status on install-maven / install-pytest
rewind install-gradle --uninstall                      # Also --uninstall on install-maven / install-pytest

# Pick a richer Gradle trace tier (still zero disk writes on passing runs):
rewind install-gradle --always-on --profile-tier tier1 # Recommended: build metadata + lightweight JVM event ring
rewind install-gradle --always-on --profile-tier tier2 # Adds SyncSketchV1 (sync/lock/thread sketch) for faster repro
```

| Profile Tier | What It Captures (Flushed on Failure Only) | Measured Overhead | Pass Disk Writes |
|---|---|---:|---:|
| `tier0` | Task timeline/order, exception chain, exact test launch spec (JDK/Python, args, classpath/env hashes), git/host context | **`< 1%`** (~0.8%) | **0** |
| `tier1` | Everything in `tier0` + in-memory agent ring buffer (no bytecode rewriting): thread lifecycle, uncaught exceptions, test boundaries | **`< 2%`** (~1.0%) | **0** |
| `tier2` | Everything in `tier1` + `rewind-sync-sketch/v1` (sampled/lightweight lock, handoff, and cross-thread sync edges to guide later schedule search) | **`< 5%`** (~2.3%) | **0** |

**Per-build Gradle controls & opt-out:**
```bash
# Try on a single build without installing into ~/.gradle/init.d/
rewind install-gradle
./gradlew -I ~/.rewind/gradle/rewind-profile-init.gradle.kts -Prewind.profile=tier1 test

# Override tier or disable for a single build
./gradlew test -Prewind.profile=tier2
./gradlew test -Prewind.profile=off        # Or: REWIND_PROFILE=off ./gradlew test
```

*(Need only passive Gradle failure reports without capsules? Apply the standalone 36 KB `dev.rewind.diagnose` plugin — 0% pass overhead, writes `build/reports/rewind/failure-report.json` on failure.)*

### Step 2: Import CI logs / JUnit XML (optional zero-install path)

Already have a failing CI log or JUnit XML without always-on profiling installed? Synthesize an offline `capsule-v2.bin` failure anchor (failing test id, exception, message, stack frames; no launch inputs) plus an `ExpectedSignature` and, when one is inferred, a `FaultSpec`:

```bash
rewind import-failure --input ci-failure.log --out-capsule capsule-v2.bin --out-signature sig.json --json
rewind import-failure --input build/test-results/test/TEST-com.example.MyTest.xml --out-capsule capsule-v2.bin
rewind import-failure --log 'java.lang.AssertionError: boom' --out-capsule capsule-v2.bin   # inline text instead of --input
```

A JUnit XML report with several failures exports the first one and says so; pick another with `--select <N|TEST_ID>`.

### Step 3: Reproduce & localize with `rewind repro`

```bash
# Automatically find and reproduce the latest capsule-v1.json
rewind repro --last

# Or point to a specific capsule (capsule-v1.json, rewind-bazel-capsule.json, or an imported capsule-v2.bin)
rewind repro path/to/capsule-v1.json --seeds 200 --jobs 2
rewind repro capsule-v2.bin --dir path/to/project --seeds 200 --jobs 2
rewind repro capsule-v2.bin --dir path/to/project --target com.example.MyTest#myTest   # when the log named no test
```

`rewind repro` runs a **6-stage pipeline**:
0. **Environment parity check**: compares local OS, JDK, CPU, and classpath hashes against the capsule and flags any `envMismatches`.
1. **Infrastructure triage**: checks for OOM, port collisions, or network/tooling failures before blaming test logic.
2. **Uninstrumented reruns**: reruns the launch to separate deterministic failures from flakes.
3. **Order probe and sketch-guided schedule search**: checks test-order pollution, then feeds any captured `SyncSketchV1` into Rewind's deterministic scheduler up to `--seeds`.
4. **Counterfactual causal proof**: runs `rewind prove` on a reproduced failure to emit a structured verdict (`deterministic_failure`, `flake_proven`, `flake_suspected`, `infrastructure`, or `inconclusive`).
5. **Culprit attribution**: ranked **`[PROVEN]`** vs **`[candidate]`** culprit source ranges.

An imported `capsule-v2.bin` records no launch inputs. For a JVM test (`pkg.Class#method`) `repro` builds the launch locally (`--cp`, or the same Gradle/Maven/classpath resolution `rewind check` uses under `--dir`, and the local JDK) and runs the pipeline above, with the imported failure as the expected signature; nothing from the capsule is executed. When the target is unknown, is a pytest node id, or the classpath cannot be resolved, `repro` prints a diagnosis-only report (verdict `inconclusive`, reason `diagnosis_only: ...`) saying what is missing, with runnable `next` commands. A synthesized `FaultSpec` is not applied by `repro`; pass it to `rewind check --fault-spec`.

A `rewind-bazel-capsule.json` (from `rewind bazel-wrap`) is replayed through Bazel, not the JVM pipeline: `--dir` must be the Bazel workspace root, and `repro` runs `bazel test --run_under="<this rewind> bazel-wrap --seed S --strategy X ..." -- <label>` with `bazel` from `--bazel` or PATH (`bazelisk` as fallback). Only the capsule's label (checked against a strict grammar), seed and strategy are used; its recorded command, args and env are never executed. The recorded seed is rerun 3 times; when the fresh capsules confirm the Rewind scheduler was active (JVM), up to `min(--seeds, 8)` other seeds follow. Verdicts: `deterministic_failure`, `flake_suspected` (`nondeterministic_reruns` or `schedule_dependent_under_bazel_wrap`), or `inconclusive` (`not_reproduced`, `reproduced_at_recorded_seed`, `bazel_error`, `bazel_timeout`, ...); there is no proof stage. Each run is capped by `--bazel-timeout-secs` (default 600). A recorded capsule that sits under `bazel-testlogs/` is copied to `.rewind-rt/bazel-capsules/` first, because every run clears that directory.

**Next steps after `rewind repro`:**
```bash
# Inspect exact threads, held locks, and stacks at the deciding step
rewind where <RUN_ID> --step <STEP>

# If local reruns stay green, audit all 7 control-plane checks against the capsule
rewind why-no-repro <RUN_ID> --capsule capsule-v1.json   # any capsule format; fields it does not record are reported as such

# After fixing the bug, verify the saved proof flips to FIXED
rewind prove --verify <PROOF_JSON>
```

Run `rewind install-gradle --help`, `rewind install-maven --help`, `rewind install-pytest --help`, `rewind import-failure --help`, `rewind repro --help`, and `rewind why-no-repro --help` for full options and JSON schemas.

---

## 3. Autonomous Flake Hunting (`rewind unleash`) & PR Diff Classification

Sweep an unfamiliar repository automatically, triage PR failures, or capture zero-pollution capsules in Bazel:

```bash
# Hunt a compiled JVM suite for flaky tests (nothing is compiled for you):
# baselines -> NonDex / order / clock-tz-locale / schedule probes picked by a Thompson bandit
# -> replay + passing twin -> admitted flakes with category, repro command and fix hint.
# Exit 0 = nothing admitted, 1 = flaky tests found, 2 = inconclusive (e.g. not compiled).
rewind unleash --dir . --cp "$CP" --test-classes build/classes/java/test --time-budget 15m --out unleash.json

# DeFlaker-style PR diff classification (separates LikelyRegression from PreExistingFlake)
rewind classify-diff --git-range HEAD~1..HEAD --test-id com.example.MyTest#myTest

# Zero-pollution Bazel --run_under wrapper for failure-capsule capture
bazel test //... --run_under="rewind bazel-wrap --seed 0 --strategy pct --"
```

---

## 4. Static Bytecode & Gradle Hermeticity Auditing

Catch concurrency hazards, focus scheduling on crash traces, and verify Gradle Configuration Cache and incremental compilation determinism statically or in two runs:

```bash
# Static bytecode verification of project classes, Gradle tasks, and buildSrc
rewind audit-bytecode --project-dir . --gradle --json

# Crash-trace slicing -> surgical schedule search focused on crash-relevant BCI sites
rewind slice-crash -c build/classes/java/main --stack-trace-file crash.txt --output-bci-set target-bci.json
rewind check --strategy surgical --target-bci-set target-bci.json --cp build/classes/java/test --junit -- com.example.MyTest#myTest

# 2-run cold -> warm Gradle Configuration Cache proof & problem parser
rewind verify-config-cache --dir . -- build

# Incremental vs clean .class ABI & bytecode fingerprint verification (Java / Kotlin / Scala)
rewind verify-ic --dir . -- classes testClasses
```

---

## 5. Install the CLIs & Gradle Init Script

**One-liner** (needs `cargo`; `java` 17+ for the JVM/Gradle parts). It builds the JVM jars first, then all four binaries with `cargo build --locked --release` from the same checkout, and installs:

| Where | What |
| --- | --- |
| `~/.local/bin/` (`REWIND_BIN_DIR`) | `rewind`, `rewindjvm`, `rewindpy`, `rewind-mcp` |
| `~/.rewind/lib/` (`REWIND_HOME`) | `rewind-agent-all.jar`, `rewind-gradle-plugin.jar`, `rewind-diagnose-plugin.jar` |
| `~/.rewind/gradle/` | `rewind-init.gradle.kts`, `rewind-diagnose-init.gradle.kts`, `rewind-profile-init.gradle.kts` (the same set `rewind install-gradle` writes) |
| `~/.rewind/python/src/` | the `rewindpy` runtime, used when the target interpreter cannot import `rewindpy` itself |
| `~/.rewind/env.sh` | exports `REWIND_HOME` and adds the bin dir to `PATH` |

```bash
curl -fsSL https://raw.githubusercontent.com/uhvesta/rewind/main/install.sh | bash
source ~/.rewind/env.sh
```

Without `java` on `PATH` it installs a Python-only setup and says so. It writes nothing outside `REWIND_HOME` and `REWIND_BIN_DIR` (apart from cargo/Gradle build outputs and caches) and exits non-zero if any step fails; `bash install.sh --help` lists the overrides. From a checkout, `scripts/install_smoke_test.sh` installs into a throwaway `HOME` and checks the result.

*(Pass `--with-plugins` via `bash -s -- --with-plugins` to also install plugins for any detected Claude Code / Copilot CLI / Antigravity installations; a failed plugin step is reported as a warning.)*

Or install the unified Rust CLI (or individual binaries) with Cargo. Binaries built this way from a fresh clone embed no JVM agent or Gradle plugin jars, so JVM and Gradle commands need `install.sh` (or a local `java/` build before `cargo install --path`):

```bash
cargo install --git https://github.com/uhvesta/rewind.git rewind-cli
# Or install individual binaries:
cargo install --git https://github.com/uhvesta/rewind.git rewind-cli rewindjvm-cli rewindpy-cli rewind-mcp
```

---

## 6. Install the Agent Plugins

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

## 7. Usage & Project Integration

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
