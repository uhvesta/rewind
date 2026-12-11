---
name: rewind-boundary
description: >-
  Debug flakes across async executor/framework boundaries, CI load pressure,
  fixed-port parallel test collisions, HTTP keep-alive/connection-reuse bugs,
  and remote HTTP/gRPC stream resets, or accelerate deep-prefix proofs and
  Gradle auto-bisect with snapshots (`turbo`/`criu`/`vm`) and hermetic JDKs.
compatibility: "Requires rewind / rewind-mcp on PATH; CRIU/VM modes require supported Linux/Lima hosts probed via rewind snapshot-doctor."
---

# Rewind Boundary Perturbation, Snapshots & Hermetic Toolchains

## Intent & Outcome

Expose and prove concurrency, network, port, and build-hermeticity flakes that hide behind framework executors, remote endpoints, or slow prefixes by composing opt-in boundary controls onto `check`, `prove`, and `bisect-tasks`. A successful outcome requires:

1. **Controlled boundary**: Every async queue, unmanaged thread, ephemeral port range, or RPC/HTTP fault boundary relevant to the flake is deterministically instrumented or isolated (`--unmanaged`, `--executor-descriptors`, `--queue-delay-max-ms`, `--port-isolation`, `--fault-spec`).
2. **Accelerated proof & isolation**: Deep prefixes, cross-OS/filesystem build audits, and Gradle task bisection reuse keypoint snapshots (`--snapshot-mode turbo|criu|vm`) and hermetic GPLv2+CE JDKs (`jdk-fetch`) without altering target semantics.
3. **Verified fix**: Re-run the same boundary configuration across **`seeds >= 200`** (`failed == 0` over `valid_runs`) for test flakes or **`seeds >= 10`** (`failed == 0`, `output_variants <= 1`) for Gradle build checks, plus the uninstrumented suite.

## How Rewind Works (Brief Overview)

**Execution & network boundary controls** compose orthogonally on `rewind check` and `rewind prove`: `--unmanaged` (`adopt`/`ignore`/`fail`) and `--executor-descriptors` pull custom thread pools into the cooperative scheduler; `--queue-delay-max-ms` (paired with `sweep-queue-delay`) injects bounded dispatch delays to expose short-timeout CI load races; `--port-isolation` assigns per-worker ephemeral port ranges to eliminate parallel bind collisions; and `--fault-spec` (extracted from logs/capsules via `rewind fault-spec`) deterministically triggers HTTP/gRPC/socket stream resets, connection reuse/keep-alive closures, or status errors.

**Snapshots, hermetic JDKs & build sandboxes** accelerate deep-prefix replay and cross-environment audits: `snapshot-doctor` checks CoW (`turbo`), `criu`, and open-source Linux VM (`vm`) readiness; `jdk-fetch` caches SHA-256-verified GPLv2+CE JDKs for deterministic offline `--jdk-vendor`/`--jdk-version` runs; and `verify-inputs --vm`, `audit-relocatability --vm-matrix`, and `audit-build-syscalls` catch undeclared inputs and OS/case-sensitivity leaks.

## Workflow & Proof Bar

1. **Match the boundary to the symptom**:
   - Async/pool or CI-load timeout flakes: add `--unmanaged adopt`, `--executor-descriptors <json>`, or `--queue-delay-max-ms <ms>` (use `rewind sweep-queue-delay` to binary-search the delay threshold).
   - Fixed-port parallel test collisions: enable `--port-isolation` on `check` / `prove` to isolate per-worker port blocks.
   - HTTP keep-alive/connection-reuse or remote HTTP/gRPC stream resets: extract `rewind-fault-spec/v1` rules with `rewind fault-spec` and replay via `check --fault-spec` / `prove --fault-spec`.
   - Deep prefixes, Gradle task bisection, or cross-OS build drift: run `rewind snapshot-doctor` and `rewind jdk-fetch`, then pass `--snapshot-mode turbo|criu|vm` to `check` / `prove` / `bisect-tasks`, or run `verify-inputs --vm`, `audit-relocatability --vm-matrix`, and `audit-build-syscalls`.
2. **Localize & prove**: Inspect `where` / `rewind_where` at `decidingStep` before editing, and verify counterfactual necessity/sufficiency with `rewind prove` (re-verifying after the fix with `rewind prove --verify`).
3. **Meet the proof bar**: Pass **`seeds >= 200`** under the matching boundary flags (`failed == 0` over `valid_runs`, zero suppressed `unmanaged_error`/`divergence`) plus the uninstrumented test suite (`seeds >= 10`, `output_variants <= 1` for Gradle builds).

## Where to Learn Exact Tool Usage

Discover flags, inline fault-spec syntax, snapshot capabilities, and JDK matrices directly from the tools:

- **CLI self-help**: `rewind check --help`, `rewind fault-spec --help`, `rewind sweep-queue-delay --help`, `rewind snapshot-doctor --help`, `rewind jdk-fetch --help`, `rewind prove --help`, `rewind bisect-tasks --help`, `rewind verify-inputs --help`, `rewind audit-relocatability --help`, and `rewind audit-build-syscalls --help`.
