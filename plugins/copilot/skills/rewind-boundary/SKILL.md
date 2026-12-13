---
name: rewind-boundary
description: >-
  Layer composable opt-in boundary controls onto `check`, `prove`, `fork`,
  `fork-sweep`, `minimize`, and Gradle build commands when flakes escape default
  scheduling, hit parallel fixed-port collisions or HTTP/gRPC faults, need
  deep-prefix snapshot acceleration, or require hermetic JDKs. Route pure
  in-process scheduling/timing/order flakes to `rewind-debug`, Gradle
  build/task/cache diagnosis to `rewind-gradle-build`, and `capsule-v1.json`
  reproduction to `rewind-repro`.
compatibility: "Requires rewind / rewind-mcp on PATH; `check-build --vm-offline` needs a Lima host probed via rewind snapshot-doctor."
---

# Rewind Boundary Perturbation, Snapshots & Hermetic Toolchains

## Goal & Proof Bar

Expose and prove concurrency, queue-delay, fixed-port, RPC/HTTP fault, and toolchain/OS boundary flakes by layering opt-in controls orthogonally onto scheduling and build commands without altering target semantics.

- **Causal localization & proof**: Isolate the failure under the matching boundary flags, inspect `where` / `rewind_where` at `decidingStep` before editing source code, and verify fixes with `prove` -> `prove --verify` (`FIXED`).
- **Proof bar**: Re-run under the active boundary flags for **`seeds >= 200`** (`failed == 0` over `valid_runs`, zero suppressed `unmanaged_error` or `divergence`) plus the uninstrumented suite for test flakes, or **`seeds >= 10`** (`failed == 0`, `output_variants <= 1`) for Gradle builds.

## Mental Model & Decision Flow

Boundary controls compose orthogonally onto `check`, `prove`, `fork`, `fork-sweep`, `minimize`, and Gradle build commands across opt-in families:

- **Async/executor boundaries**: `--unmanaged`, `--executor-descriptors`, `--queue-delay-max-ms`, and `sweep-queue-delay` bring custom pools into cooperative scheduling and expose short-timeout CI dispatch races.
- **Network, chaos & wire-replay boundaries**: `--port-isolation`, `--fault-spec`, and `fault-spec` isolate per-worker ephemeral port blocks and deterministically inject HTTP/gRPC stream resets or connection-reuse faults; strictly opt-in chaos & wire-replay flags (`--tz-chaos`, `--locale-chaos`, `--fs-chaos`, `--dns-chaos`, `--net-record`, `--net-replay`, `--propagate-children` — never enabled by `--all-deterministic`) perturb environment/OS/DNS assumptions and record/replay wire traffic across child processes.
- **Snapshots**: `--snapshot-mode turbo` accelerates deep-prefix forks, proofs, and task bisection by in-process replay of the parent schedule prefix (no process image is captured); `--snapshot-mode criu` and `vm` are not implemented and are refused. `snapshot-doctor` reports detected tools.
- **Hermetic GPLv2+CE JDKs & Bazel `--run_under`**: `jdk-fetch` (paired with `--jdk-vendor` / `--jdk-version`) pins deterministic, offline-cached toolchains; `bazel-wrap` wraps `bazel test --run_under="rewind bazel-wrap ..."` for zero-pollution failure-capsule capture in Bazel tests.

1. **Match boundary flags to symptom**: Select only the boundary family matching the symptom (async pool/delay, port/fault injection, chaos/wire-replay, turbo snapshot mode, hermetic JDK, or `bazel-wrap` for Bazel targets) and compose it onto `check`, `prove`, `fork`, `fork-sweep`, `minimize`, or Gradle build commands (`check-build`, `prove-build`, `bisect-tasks`).
2. **Localize & prove**: Inspect `where` / `rewind_where` at `decidingStep` before editing source code, then construct and re-verify counterfactual proof (`prove` and `prove --verify` -> `FIXED`).
3. **Verify under boundary**: Pass **`seeds >= 200`** (`failed == 0` over `valid_runs`) + uninstrumented suite for tests, or **`seeds >= 10`** (`failed == 0`, `output_variants <= 1`) for Gradle builds, keeping the same boundary flags active.

## SOT Pointers

- **CLI self-help**: `rewind <cmd> --help` for `check`, `prove`, `sweep-queue-delay`, `fault-spec`, `snapshot-doctor`, `jdk-fetch`, `bazel-wrap`, `fork`, `fork-sweep`, `minimize`, `check-build`, `prove-build`, and `bisect-tasks`.
- **MCP tool schemas**: `rewind_check`, `rewind_prove`, `rewind_why_no_repro`, and `rewind_where`.
