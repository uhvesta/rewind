---
name: rewind-boundary
description: >-
  Layer composable opt-in boundary controls onto `check`, `prove`, `replay
  fork`, `replay fork-sweep`, `replay minimize`, and Gradle build commands when
  flakes escape default scheduling, hit parallel fixed-port collisions or
  HTTP/gRPC faults, need deep-prefix snapshot acceleration, or require hermetic
  JDKs. Route pure in-process scheduling/timing/order flakes to `rewind-debug`,
  Gradle build/task/cache diagnosis to `rewind-gradle-build`, and
  `capsule-v1.json` reproduction to `rewind-repro`.
compatibility: "Requires rewind on PATH; `build check --vm-offline` needs a Lima host probed via rewind setup doctor."
---

# Rewind Boundary Perturbation, Snapshots & Hermetic Toolchains

## Goal & Proof Bar

Expose and prove concurrency, queue-delay, fixed-port, RPC/HTTP fault, and toolchain/OS boundary flakes by layering opt-in controls orthogonally onto scheduling and build commands without altering target semantics.

- **Causal localization & proof**: Isolate the failure under the matching boundary flags, inspect `rewind inspect where` at `decidingStep` before editing source code, and verify fixes with `rewind prove` -> `rewind prove --verify` (`FIXED`).
- **Proof bar**: Re-run under the active boundary flags for **`seeds >= 200`** (`failed == 0` over `valid_runs`, zero suppressed `unmanaged_error` or `divergence`) plus the uninstrumented suite for test flakes, or **`seeds >= 10`** (`failed == 0`, `output_variants <= 1`) for Gradle builds.

## Mental Model & Decision Flow

Boundary controls compose orthogonally onto `check`, `prove`, `replay fork`, `replay fork-sweep`, `replay minimize`, and Gradle build commands (`build check`, `prove build`, `bisect tasks`) across opt-in families:

- **Async/executor boundaries**: `--unmanaged`, `--executor-descriptors`, `--queue-delay-max-ms`, and `check --sweep-queue-delay` (or `bisect time --queue-delay`) bring custom pools into cooperative scheduling and expose short-timeout CI dispatch races.
- **Network, chaos & wire-replay boundaries**: `--port-isolation` and `--fault-spec` isolate per-worker ephemeral port blocks and deterministically inject HTTP/gRPC stream resets or connection-reuse faults; strictly opt-in chaos & wire-replay flags (`--tz-chaos`, `--locale-chaos`, `--fs-chaos`, `--dns-chaos`, `--net-record`, `--net-replay`, `--propagate-children` — never enabled by `--all-deterministic`) perturb environment/OS/DNS assumptions and record/replay wire traffic across child processes.
- **Snapshots**: `--snapshot-mode turbo` accelerates deep-prefix forks, proofs, and task bisection by in-process replay of the parent schedule prefix (no process image is captured); `--snapshot-mode criu` and `vm` are not implemented and are refused. `setup doctor` reports detected tools.
- **Hermetic GPLv2+CE JDKs & Bazel `--run_under`**: `setup jdk` (paired with `--jdk-vendor` / `--jdk-version`) pins deterministic, offline-cached toolchains; Bazel targets use `rules_rewind` (`--run_under="rewind bazel-wrap ..."`) for zero-pollution failure-capsule capture.

1. **Match boundary flags to symptom**: Select only the boundary family matching the symptom (async pool/delay, port/fault injection, chaos/wire-replay, turbo snapshot mode, hermetic JDK, or Bazel `rules_rewind`) and compose it onto `check`, `prove`, `replay fork`, `replay fork-sweep`, `replay minimize`, or Gradle build commands (`build check`, `prove build`, `bisect tasks`).
2. **Localize & prove**: Inspect `rewind inspect where` at `decidingStep` before editing source code, then construct and re-verify counterfactual proof (`rewind prove` and `rewind prove --verify` -> `FIXED`).
3. **Verify under boundary**: Pass **`seeds >= 200`** (`failed == 0` over `valid_runs`) + uninstrumented suite for tests, or **`seeds >= 10`** (`failed == 0`, `output_variants <= 1`) for Gradle builds, keeping the same boundary flags active.

## SOT Pointers

- **CLI self-help**: `rewind <cmd> --help` for `check`, `prove`, `prove build`, `bisect time`, `bisect tasks`, `setup doctor`, `setup jdk`, `replay fork`, `replay fork-sweep`, `replay minimize`, `build check`, `inspect where`, and `inspect why-no-repro` (pass `--json` for structured output).
