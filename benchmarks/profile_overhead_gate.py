#!/usr/bin/env python3
"""Profile overhead and failure-only persistence gate for Rewind (Track E / E7).

Validates all three always-on profiling tiers:
  - Tier 0 (Gradle build profiler via ``rewind-profile-init.gradle.kts``):
      * Baseline with kill switch (``-Prewind.profile=off``) vs ``-Prewind.profile=tier0``
      * Zero ``capsule-v1.json`` writes on passing builds and when kill switch is ``off``
      * Complete ``rewind-capsule/v1`` artifact emitted on failing builds
      * Overhead budget default: <= 1.0%
  - Tier 1 (JVM lifecycle/exception profiler ``mode=profile,tier=tier1``):
      * Zero disk writes in ``pass_dir`` across all passing iterations
      * Valid ``rewind-tier1-events/v1`` artifact on uncaught failure
      * Overhead budget default: <= 2.0%
  - Tier 2 (JVM synchronization sketch ``mode=profile,tier=tier2``):
      * Zero disk writes in ``pass_dir`` across all passing iterations
      * Valid ``rewind-sync-sketch/v1`` artifact on uncaught failure, detecting ``auto_sampled``
      * Overhead budget default: <= 5.0%
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tempfile
import textwrap
import time
from typing import Any, Callable, Mapping, Sequence


ALL_TIERS: tuple[str, ...] = ("tier0", "tier1", "tier2")
DEFAULT_BUDGETS_PCT: dict[str, float] = {
    "tier0": 1.0,
    "tier1": 2.0,
    "tier2": 5.0,
}

SYNC_EVENT_TOKENS: tuple[str, ...] = (
    "MONITOR",
    "LOCK",
    "UNLOCK",
    "EXECUTOR",
    "FUTURE",
    "SYNC",
    "WAIT",
    "NOTIFY",
    "PARK",
    "UNPARK",
    "SEMAPHORE",
    "LATCH",
    "BARRIER",
    "PHASER",
    "COMPLETABLE",
    "ACQUIRE",
    "RELEASE",
    "SUBMIT",
    "COMPLETE",
    "THREAD",
    "FORK",
    "JOIN",
)

CommandRunner = Callable[..., subprocess.CompletedProcess[str]]


@dataclass(frozen=True)
class OverheadMetrics:
    """Latency summary and signed/clamped percentage overhead between baseline and tier."""

    baseline_median_s: float
    baseline_mean_s: float
    baseline_stdev_s: float
    baseline_samples_s: tuple[float, ...]
    tier_median_s: float
    tier_mean_s: float
    tier_stdev_s: float
    tier_samples_s: tuple[float, ...]
    overhead_pct: float
    effective_overhead_pct: float


@dataclass(frozen=True)
class ValidationOutcome:
    """Result of validating a captured failure artifact against its schema."""

    valid: bool
    errors: tuple[str, ...] = ()
    details: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True)
class TierGateResult:
    """Complete measurement, persistence, validation, and kill-switch record for one tier."""

    tier: str
    budget_pct: float
    metrics: OverheadMetrics | None
    zero_disk_writes_on_pass: bool
    pass_run_unexpected_files: tuple[str, ...] = ()
    failure_artifact_present: bool = False
    failure_artifact_path: str | None = None
    artifact_validation: ValidationOutcome | None = None
    kill_switch_verified: bool = True
    error: str | None = None


@dataclass(frozen=True)
class TierEvaluation:
    """Pass/fail verdict for a single tier."""

    tier: str
    passed: bool
    within_budget: bool
    persistence_ok: bool
    validation_ok: bool
    kill_switch_ok: bool
    auto_sampled: bool
    failure_reasons: tuple[str, ...]


@dataclass(frozen=True)
class GateEvaluation:
    """Overall gate pass/fail verdict across all evaluated tiers."""

    overall_passed: bool
    tier_evaluations: dict[str, TierEvaluation]
    failure_reasons: tuple[str, ...]


def default_repo_root() -> Path:
    """Return the repository root assuming this file lives under ``benchmarks/``."""
    return Path(__file__).resolve().parent.parent


def _is_macos_java_stub(java_bin: Path) -> bool:
    """Return True if ``java_bin`` points to macOS's ``/usr/bin/java`` stub."""
    try:
        resolved = java_bin.resolve()
    except OSError:
        resolved = java_bin
    return str(java_bin) == "/usr/bin/java" or str(resolved) == "/usr/bin/java"


def _is_valid_jdk_home(candidate: Path) -> bool:
    """Return True when ``candidate`` contains real ``java`` and ``javac`` executables."""
    java_bin = candidate / "bin" / "java"
    javac_bin = candidate / "bin" / "javac"
    return (
        java_bin.is_file()
        and javac_bin.is_file()
        and not _is_macos_java_stub(java_bin)
    )


def find_java_home(explicit: str | None = None) -> Path:
    """Locate a real JDK home (avoiding the macOS ``/usr/bin/java`` stub)."""
    if explicit is not None:
        cand = Path(explicit).expanduser()
        if not _is_valid_jdk_home(cand):
            raise FileNotFoundError(
                f"Invalid --java-home '{explicit}': expected bin/java and bin/javac in a real JDK."
            )
        return cand

    env_java_home = os.environ.get("JAVA_HOME", "").strip()
    if env_java_home:
        cand = Path(env_java_home).expanduser()
        if _is_valid_jdk_home(cand):
            return cand

    fallback_mac = Path("/Library/Java/JavaVirtualMachines/jdk-17.0.5.jdk/Contents/Home")
    if _is_valid_jdk_home(fallback_mac):
        return fallback_mac

    java_home_helper = Path("/usr/libexec/java_home")
    if java_home_helper.is_file():
        probe = subprocess.run(
            [str(java_home_helper)],
            capture_output=True,
            text=True,
            check=False,
        )
        if probe.returncode == 0 and probe.stdout.strip():
            cand = Path(probe.stdout.strip())
            if _is_valid_jdk_home(cand):
                return cand

    which_java = shutil.which("java")
    if which_java:
        java_path = Path(which_java)
        if not _is_macos_java_stub(java_path):
            resolved_home = java_path.resolve().parent.parent
            if _is_valid_jdk_home(resolved_home):
                return resolved_home

    raise FileNotFoundError(
        "Unable to locate a real JDK (JAVA_HOME, jdk-17.0.5.jdk, or PATH java with javac). "
        "Pass --java-home explicitly."
    )


def find_agent_jar(explicit: str | None = None, *, repo_root: Path | None = None) -> Path:
    """Locate the shaded ``rewind-agent`` fat jar."""
    if explicit is not None:
        cand = Path(explicit).expanduser()
        if not cand.is_file():
            raise FileNotFoundError(f"Agent jar not found at --agent-jar '{explicit}'.")
        return cand

    root = repo_root or default_repo_root()
    libs_dir = root / "java" / "rewind-agent" / "build" / "libs"
    preferred = libs_dir / "rewind-agent-all.jar"
    if preferred.is_file():
        return preferred

    if libs_dir.is_dir():
        candidates = sorted(
            p
            for p in libs_dir.glob("*-all.jar")
            if p.is_file()
            and not p.name.endswith("-sources.jar")
            and not p.name.endswith("-javadoc.jar")
        )
        if candidates:
            return candidates[0]

    raise FileNotFoundError(
        f"Could not find rewind-agent *-all.jar under {libs_dir}. "
        "Build :rewind-agent:shadowJar or pass --agent-jar."
    )


def find_plugin_jar(explicit: str | None = None, *, repo_root: Path | None = None) -> Path:
    """Locate the ``rewind-gradle-plugin`` jar."""
    if explicit is not None:
        cand = Path(explicit).expanduser()
        if not cand.is_file():
            raise FileNotFoundError(f"Plugin jar not found at --plugin-jar '{explicit}'.")
        return cand

    root = repo_root or default_repo_root()
    libs_dir = root / "java" / "rewind-gradle-plugin" / "build" / "libs"
    if libs_dir.is_dir():
        candidates = sorted(
            p
            for p in libs_dir.glob("rewind-gradle-plugin*.jar")
            if p.is_file()
            and not p.name.endswith("-sources.jar")
            and not p.name.endswith("-javadoc.jar")
            and not p.name.endswith("-plain.jar")
        )
        if candidates:
            return candidates[0]

    raise FileNotFoundError(
        f"Could not find rewind-gradle-plugin*.jar under {libs_dir}. "
        "Build :rewind-gradle-plugin:jar or pass --plugin-jar."
    )


def find_init_script(explicit: str | None = None, *, repo_root: Path | None = None) -> Path:
    """Locate ``rewind-profile-init.gradle.kts``."""
    if explicit is not None:
        cand = Path(explicit).expanduser()
        if not cand.is_file():
            raise FileNotFoundError(f"Init script not found at --init-script '{explicit}'.")
        return cand

    root = repo_root or default_repo_root()
    cand = (
        root
        / "java"
        / "rewind-gradle-plugin"
        / "src"
        / "main"
        / "resources"
        / "rewind-profile-init.gradle.kts"
    )
    if cand.is_file():
        return cand

    raise FileNotFoundError(
        f"Could not find rewind-profile-init.gradle.kts at {cand}. Pass --init-script."
    )


def find_gradlew(*, repo_root: Path | None = None) -> Path:
    """Locate the repository Gradle wrapper ``java/gradlew``."""
    root = repo_root or default_repo_root()
    cand = root / "java" / "gradlew"
    if cand.is_file():
        return cand
    raise FileNotFoundError(f"Could not find Gradle wrapper at {cand}.")


def parse_tiers(raw: str) -> tuple[str, ...]:
    """Parse and validate a comma-separated list of profile tiers."""
    parts = [part.strip().lower() for part in raw.split(",") if part.strip()]
    if not parts:
        raise ValueError("--tiers must specify at least one tier from tier0, tier1, tier2.")
    unknown = [part for part in parts if part not in ALL_TIERS]
    if unknown:
        raise ValueError(
            f"Unsupported tier(s) {unknown!r}; expected a subset of {list(ALL_TIERS)!r}."
        )
    deduped: list[str] = []
    for part in parts:
        if part not in deduped:
            deduped.append(part)
    return tuple(deduped)


def compute_overhead_pct(
    baseline_samples: Sequence[float],
    tier_samples: Sequence[float],
) -> OverheadMetrics:
    """Compute median-based overhead percentage and summary statistics."""
    baseline = [float(x) for x in baseline_samples]
    tier = [float(x) for x in tier_samples]
    if not baseline:
        raise ValueError("baseline_samples must not be empty")
    if not tier:
        raise ValueError("tier_samples must not be empty")

    baseline_median = statistics.median(baseline)
    if baseline_median <= 0.0:
        raise ValueError(f"baseline median duration must be > 0, got {baseline_median}")

    tier_median = statistics.median(tier)
    baseline_mean = statistics.mean(baseline)
    tier_mean = statistics.mean(tier)
    baseline_stdev = statistics.stdev(baseline) if len(baseline) >= 2 else 0.0
    tier_stdev = statistics.stdev(tier) if len(tier) >= 2 else 0.0

    overhead_pct = ((tier_median - baseline_median) / baseline_median) * 100.0
    effective_overhead_pct = max(0.0, overhead_pct)

    return OverheadMetrics(
        baseline_median_s=baseline_median,
        baseline_mean_s=baseline_mean,
        baseline_stdev_s=baseline_stdev,
        baseline_samples_s=tuple(baseline),
        tier_median_s=tier_median,
        tier_mean_s=tier_mean,
        tier_stdev_s=tier_stdev,
        tier_samples_s=tuple(tier),
        overhead_pct=overhead_pct,
        effective_overhead_pct=effective_overhead_pct,
    )


def validate_capsule_v1(payload: Any) -> ValidationOutcome:
    """Validate a Tier 0 ``capsule-v1.json`` payload (``rewind-capsule/v1``)."""
    errors: list[str] = []
    if not isinstance(payload, dict):
        return ValidationOutcome(valid=False, errors=("capsule payload must be a JSON object",))

    schema_version = payload.get("schemaVersion")
    if schema_version != "rewind-capsule/v1":
        errors.append(
            f"expected schemaVersion 'rewind-capsule/v1', got {schema_version!r}"
        )

    build_outcome = payload.get("buildOutcome")
    failures = payload.get("failures")
    has_nonempty_failures = isinstance(failures, list) and len(failures) > 0
    if build_outcome != "FAILED":
        errors.append(f"expected buildOutcome 'FAILED', got {build_outcome!r}")
    if not has_nonempty_failures:
        errors.append("expected non-empty 'failures' list")

    tasks = payload.get("tasks")
    if not isinstance(tasks, list):
        errors.append("expected 'tasks' list")

    details = {
        "build_outcome": build_outcome,
        "failure_count": len(failures) if isinstance(failures, list) else 0,
        "task_count": len(tasks) if isinstance(tasks, list) else 0,
    }
    return ValidationOutcome(valid=len(errors) == 0, errors=tuple(errors), details=details)


def validate_tier1_events_v1(payload: Any) -> ValidationOutcome:
    """Validate a Tier 1 events artifact (``rewind-tier1-events/v1``)."""
    errors: list[str] = []
    if not isinstance(payload, dict):
        return ValidationOutcome(valid=False, errors=("tier1 payload must be a JSON object",))

    schema_version = payload.get("schemaVersion")
    if schema_version != "rewind-tier1-events/v1":
        errors.append(
            f"expected schemaVersion 'rewind-tier1-events/v1', got {schema_version!r}"
        )

    events = payload.get("events")
    if not isinstance(events, list) or len(events) == 0:
        errors.append("expected non-empty 'events' list")

    top_exc = payload.get("exceptionChain")
    event_exc_count = 0
    if isinstance(events, list):
        for ev in events:
            if isinstance(ev, dict) and isinstance(ev.get("exceptionChain"), list):
                event_exc_count += len(ev["exceptionChain"])

    if top_exc is not None:
        if not isinstance(top_exc, list) or len(top_exc) == 0:
            errors.append("expected non-empty 'exceptionChain' list")
        exc_count = len(top_exc) if isinstance(top_exc, list) else 0
    elif event_exc_count > 0:
        exc_count = event_exc_count
    else:
        errors.append("missing or empty 'exceptionChain'")
        exc_count = 0

    details = {
        "event_count": len(events) if isinstance(events, list) else 0,
        "exception_chain_count": exc_count,
    }
    return ValidationOutcome(valid=len(errors) == 0, errors=tuple(errors), details=details)


def _is_sync_event(event: Any) -> bool:
    """Return True when an event record represents a synchronization/concurrency event."""
    if not isinstance(event, dict):
        return False
    for key in ("kind", "type", "op", "eventType"):
        raw = event.get(key)
        if isinstance(raw, str):
            upper = raw.upper()
            if any(token in upper for token in SYNC_EVENT_TOKENS):
                return True
    return False


def _detect_auto_sampled(payload: Mapping[str, Any], events: Sequence[Any]) -> bool:
    """Detect whether Tier 2 auto-sampling engaged from top-level or event metadata."""
    if payload.get("autoSampled") is True or payload.get("auto_sampled") is True:
        return True
    if payload.get("sampled") is True:
        return True
    dropped = payload.get("droppedEvents")
    if isinstance(dropped, int) and not isinstance(dropped, bool) and dropped > 0:
        return True
    sample_rate = payload.get("sampleRate")
    if isinstance(sample_rate, int) and not isinstance(sample_rate, bool) and sample_rate > 1:
        return True

    for ev in events:
        if not isinstance(ev, dict):
            continue
        if ev.get("sampled") is True or ev.get("autoSampled") is True:
            return True
        for field_name in ("detail", "note", "kind", "type"):
            val = ev.get(field_name)
            if isinstance(val, str):
                lower = val.lower()
                if "sampled@" in lower or "auto-sampled" in lower or "auto_sampled" in lower:
                    return True
                if "dropped" in lower and "sample" in lower:
                    return True
    return False


def validate_sync_sketch_v1(payload: Any) -> ValidationOutcome:
    """Validate a Tier 2 sync-sketch artifact (``rewind-sync-sketch/v1``)."""
    errors: list[str] = []
    if not isinstance(payload, dict):
        return ValidationOutcome(valid=False, errors=("tier2 payload must be a JSON object",))

    schema_version = payload.get("schemaVersion")
    if schema_version != "rewind-sync-sketch/v1":
        errors.append(
            f"expected schemaVersion 'rewind-sync-sketch/v1', got {schema_version!r}"
        )

    failure_seq = payload.get("failureSeq")
    if failure_seq is None or isinstance(failure_seq, bool) or not isinstance(failure_seq, int):
        errors.append(f"expected integer 'failureSeq', got {failure_seq!r}")

    events = payload.get("events")
    if not isinstance(events, list) or len(events) == 0:
        errors.append("expected non-empty 'events' list")
        sync_events_count = 0
    else:
        sync_events_count = sum(1 for ev in events if _is_sync_event(ev))
        if sync_events_count == 0:
            errors.append("expected 'events' to contain at least one synchronization event")

    edges = payload.get("edges")
    if not isinstance(edges, list):
        errors.append("expected 'edges' to be a list")

    auto_sampled = _detect_auto_sampled(payload, events if isinstance(events, list) else ())
    details = {
        "failure_seq": failure_seq if isinstance(failure_seq, int) and not isinstance(failure_seq, bool) else None,
        "event_count": len(events) if isinstance(events, list) else 0,
        "sync_event_count": sync_events_count,
        "edge_count": len(edges) if isinstance(edges, list) else 0,
        "auto_sampled": auto_sampled,
    }
    return ValidationOutcome(valid=len(errors) == 0, errors=tuple(errors), details=details)


def evaluate_gate_results(results: Sequence[TierGateResult]) -> GateEvaluation:
    """Evaluate all tier results against budgets, persistence, validation, and kill switch."""
    if not results:
        return GateEvaluation(
            overall_passed=False,
            tier_evaluations={},
            failure_reasons=("no tiers were evaluated",),
        )

    tier_evals: dict[str, TierEvaluation] = {}
    all_reasons: list[str] = []

    for res in results:
        reasons: list[str] = []
        if res.error is not None:
            reasons.append(f"execution error: {res.error}")

        within_budget = (
            res.metrics is not None and res.metrics.overhead_pct <= res.budget_pct
        )
        if res.metrics is None:
            reasons.append("missing latency metrics")
        elif not within_budget:
            reasons.append(
                f"overhead {res.metrics.overhead_pct:.3f}% exceeded budget {res.budget_pct:.3f}%"
            )

        persistence_ok = res.zero_disk_writes_on_pass and res.failure_artifact_present
        if not res.zero_disk_writes_on_pass:
            reasons.append(
                f"unexpected files written during passing runs: {list(res.pass_run_unexpected_files)!r}"
            )
        if not res.failure_artifact_present:
            reasons.append("missing failure artifact on failing run")

        validation_ok = (
            res.artifact_validation is not None and res.artifact_validation.valid
        )
        if res.artifact_validation is None:
            if res.failure_artifact_present:
                reasons.append("failure artifact was not validated")
        elif not res.artifact_validation.valid:
            reasons.append(
                "invalid failure artifact: " + "; ".join(res.artifact_validation.errors)
            )

        kill_switch_ok = res.kill_switch_verified
        if not kill_switch_ok:
            reasons.append("kill-switch verification failed")

        auto_sampled = False
        if res.artifact_validation is not None:
            auto_sampled = bool(res.artifact_validation.details.get("auto_sampled", False))

        tier_passed = (
            res.error is None
            and within_budget
            and persistence_ok
            and validation_ok
            and kill_switch_ok
        )
        tier_evals[res.tier] = TierEvaluation(
            tier=res.tier,
            passed=tier_passed,
            within_budget=within_budget,
            persistence_ok=persistence_ok,
            validation_ok=validation_ok,
            kill_switch_ok=kill_switch_ok,
            auto_sampled=auto_sampled,
            failure_reasons=tuple(reasons),
        )
        for reason in reasons:
            all_reasons.append(f"[{res.tier}] {reason}")

    overall_passed = all(ev.passed for ev in tier_evals.values())
    return GateEvaluation(
        overall_passed=overall_passed,
        tier_evaluations=tier_evals,
        failure_reasons=tuple(all_reasons),
    )


def _profile_workload_java_source() -> str:
    """Return the deterministic multi-threaded Java workload source for Tier 1/2."""
    return textwrap.dedent(
        """\
        import java.util.ArrayList;
        import java.util.List;
        import java.util.concurrent.Callable;
        import java.util.concurrent.CompletableFuture;
        import java.util.concurrent.ExecutorService;
        import java.util.concurrent.Executors;
        import java.util.concurrent.Future;
        import java.util.concurrent.TimeUnit;
        import java.util.concurrent.locks.ReentrantLock;

        public final class ProfileGateWorkload {
            private static final Object MONITOR = new Object();
            private static final ReentrantLock LOCK = new ReentrantLock();
            private static long sharedMonitorAcc = 0L;
            private static long sharedLockAcc = 0L;

            private static long spinMix(long seed, long iters) {
                long x = seed ^ 0x9E3779B97F4A7C15L;
                for (long i = 0L; i < iters; i++) {
                    x ^= (x << 13);
                    x ^= (x >>> 7);
                    x ^= (x << 17);
                    x += (i * 0xBF58476D1CE4E5B9L) ^ 0x94D049BB133111EBL;
                }
                return x;
            }

            public static void main(String[] args) throws Exception {
                boolean shouldFail = false;
                long workIters = 100_000_000L;
                for (int i = 0; i < args.length; i++) {
                    if ("--fail".equals(args[i])) {
                        shouldFail = true;
                    } else if ("--work-iters".equals(args[i]) && i + 1 < args.length) {
                        workIters = Long.parseLong(args[++i]);
                    }
                }

                final int workers = 4;
                final int rounds = 16;
                final long perRoundIters = Math.max(1L, workIters / (workers * rounds));
                ExecutorService pool = Executors.newFixedThreadPool(workers);
                try {
                    List<Future<Long>> futures = new ArrayList<>(workers);
                    for (int w = 0; w < workers; w++) {
                        final int workerId = w;
                        Callable<Long> task = () -> {
                            long local = 0L;
                            for (int r = 0; r < rounds; r++) {
                                long chunk = spinMix(((long) workerId << 16) + r + 1L, perRoundIters);
                                local ^= chunk;
                                synchronized (MONITOR) {
                                    sharedMonitorAcc ^= chunk;
                                }
                                LOCK.lock();
                                try {
                                    sharedLockAcc += (chunk & 0xFFFFL);
                                } finally {
                                    LOCK.unlock();
                                }
                            }
                            return local;
                        };
                        futures.add(pool.submit(task));
                    }

                    long total = 0L;
                    for (Future<Long> f : futures) {
                        total ^= f.get();
                    }

                    final long cfTotal = total;
                    final long cfIters = Math.max(1L, workIters / 16L);
                    CompletableFuture<Long> asyncStage = CompletableFuture.supplyAsync(
                        () -> spinMix(cfTotal ^ 0x12345L, cfIters),
                        pool
                    );
                    CompletableFuture<Long> manual = new CompletableFuture<>();
                    final long manualSeed = sharedLockAcc + 7L;
                    pool.submit(() -> manual.complete(spinMix(manualSeed, cfIters)));

                    long combined = total ^ asyncStage.join() ^ manual.join() ^ sharedMonitorAcc ^ sharedLockAcc;
                    if (shouldFail) {
                        throw new RuntimeException(
                            "ProfileGateWorkload simulated failure (checksum=" + combined + ")",
                            new IllegalStateException("root cause state")
                        );
                    }
                    System.out.println("PASS checksum=" + combined);
                } finally {
                    pool.shutdown();
                    pool.awaitTermination(30, TimeUnit.SECONDS);
                }
            }
        }
        """
    )


def _tier0_steady_workload_java_source() -> str:
    """Return a deterministic offline Java workload run via Gradle ``JavaExec``."""
    return textwrap.dedent(
        """\
        package demo;

        public final class SteadyWorkload {
            private static long spinMix(long seed, long iters) {
                long x = seed ^ 0x9E3779B97F4A7C15L;
                for (long i = 0L; i < iters; i++) {
                    x ^= (x << 13);
                    x ^= (x >>> 7);
                    x ^= (x << 17);
                    x += (i * 0xBF58476D1CE4E5B9L) ^ 0x94D049BB133111EBL;
                }
                return x;
            }

            public static void main(String[] args) {
                long iters = args.length > 0 ? Long.parseLong(args[0]) : 15_000_000_000L;
                long acc = spinMix(42L, iters);
                System.out.println("STEADY_OK=" + acc);
            }
        }
        """
    )


def _clean_profile_env(java_home: Path) -> dict[str, str]:
    """Build a subprocess environment pinned to ``java_home`` without ambient profile overrides."""
    env = os.environ.copy()
    for key in ("REWIND_PROFILE", "REWIND_PROFILE_TIER", "REWIND_PLUGIN_JAR"):
        env.pop(key, None)
    env["JAVA_HOME"] = str(java_home)
    env["PATH"] = f"{java_home / 'bin'}{os.pathsep}{env.get('PATH', '')}"
    return env


def _run_checked(
    cmd: Sequence[str],
    *,
    cwd: Path | None = None,
    env: Mapping[str, str] | None = None,
    runner: CommandRunner | None = None,
) -> tuple[subprocess.CompletedProcess[str], float]:
    """Run a command and return ``(CompletedProcess, wall_duration_s)``."""
    effective_runner = runner or subprocess.run
    start = time.perf_counter()
    proc = effective_runner(
        list(cmd),
        cwd=str(cwd) if cwd is not None else None,
        env=dict(env) if env is not None else None,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed = time.perf_counter() - start
    return proc, elapsed


def _calibrate_jvm_work_iters(
    java_bin: Path,
    classes_dir: Path,
    env: Mapping[str, str],
    *,
    target_s: float = 2.0,
    runner: CommandRunner | None = None,
) -> int:
    """Calibrate deterministic workload iteration count once so baseline takes ~2.0s."""
    probe_iters = 600_000_000
    proc, elapsed = _run_checked(
        [str(java_bin), "-cp", str(classes_dir), "ProfileGateWorkload", "--work-iters", str(probe_iters)],
        env=env,
        runner=runner,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"Calibration run failed (exit={proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}"
        )
    effective = max(elapsed, 0.05)
    scaled = int(probe_iters * (target_s / effective))
    return max(10_000_000, min(10_000_000_000, scaled))


def _calibrate_tier0_work_iters(
    java_bin: Path,
    classes_dir: Path,
    env: Mapping[str, str],
    *,
    target_s: float = 11.5,
    runner: CommandRunner | None = None,
) -> int:
    """Calibrate SteadyWorkload iterations so offline Gradle execution dominates --no-daemon jitter."""
    probe_iters = 800_000_000
    proc, elapsed = _run_checked(
        [str(java_bin), "-cp", str(classes_dir), "demo.SteadyWorkload", str(probe_iters)],
        env=env,
        runner=runner,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"Tier 0 calibration run failed (exit={proc.returncode}): "
            f"{proc.stderr.strip() or proc.stdout.strip()}"
        )
    effective = max(elapsed, 0.05)
    scaled = int(probe_iters * (target_s / effective))
    return max(100_000_000, min(50_000_000_000, scaled))


def _load_json_file(path: Path) -> tuple[Any | None, str | None]:
    """Read and parse JSON from ``path`` returning ``(payload, error)``."""
    try:
        raw = path.read_text(encoding="utf-8")
    except OSError as exc:
        return None, f"failed reading {path}: {exc}"
    try:
        return json.loads(raw), None
    except json.JSONDecodeError as exc:
        return None, f"invalid JSON in {path}: {exc}"


def _list_files_rel(directory: Path) -> tuple[str, ...]:
    """Return sorted relative file paths inside ``directory`` (empty if non-existent)."""
    if not directory.exists():
        return ()
    return tuple(
        sorted(str(p.relative_to(directory)) for p in directory.rglob("*") if p.is_file())
    )


def _measure_jvm_series(
    cmd: Sequence[str],
    *,
    warmup: int,
    iterations: int,
    env: Mapping[str, str],
    runner: CommandRunner | None = None,
) -> list[float]:
    """Execute ``warmup + iterations`` passing JVM runs and return timed durations."""
    samples: list[float] = []
    for idx in range(warmup + iterations):
        proc, elapsed = _run_checked(cmd, env=env, runner=runner)
        if proc.returncode != 0:
            raise RuntimeError(
                f"Expected passing JVM run (iteration {idx}) failed with exit={proc.returncode}:\n"
                f"stdout: {proc.stdout[-800:]}\nstderr: {proc.stderr[-800:]}"
            )
        if idx >= warmup:
            samples.append(elapsed)
    return samples


def _run_jvm_tier_gate(
    *,
    tier: str,
    budget_pct: float,
    java_bin: Path,
    classes_dir: Path,
    agent_jar: Path,
    work_iters: int,
    baseline_samples: Sequence[float],
    warmup: int,
    iterations: int,
    sketch_sample_rate: int,
    tier_dir: Path,
    env: Mapping[str, str],
    runner: CommandRunner | None = None,
) -> TierGateResult:
    """Measure Tier 1 or Tier 2 overhead, zero-write pass behavior, and failure artifact."""
    pass_dir = tier_dir / "pass"
    fail_dir = tier_dir / "fail"
    pass_dir.mkdir(parents=True, exist_ok=True)
    fail_dir.mkdir(parents=True, exist_ok=True)

    if tier == "tier1":
        pass_artifact = pass_dir / "tier1-events.json"
        fail_artifact = fail_dir / "tier1-events.json"
        pass_agent_arg = f"-javaagent:{agent_jar}=mode=profile,tier=tier1,eventsOut={pass_artifact}"
        fail_agent_arg = f"-javaagent:{agent_jar}=mode=profile,tier=tier1,eventsOut={fail_artifact}"
        validator = validate_tier1_events_v1
    elif tier == "tier2":
        pass_artifact = pass_dir / "tier2-sketch.json"
        fail_artifact = fail_dir / "tier2-sketch.json"
        pass_agent_arg = (
            f"-javaagent:{agent_jar}=mode=profile,tier=tier2,"
            f"sketchOut={pass_artifact},sampleRate={sketch_sample_rate}"
        )
        fail_agent_arg = (
            f"-javaagent:{agent_jar}=mode=profile,tier=tier2,"
            f"sketchOut={fail_artifact},sampleRate={sketch_sample_rate}"
        )
        validator = validate_sync_sketch_v1
    else:
        raise ValueError(f"Unsupported JVM tier: {tier!r}")

    pass_cmd = [
        str(java_bin),
        pass_agent_arg,
        "-cp",
        str(classes_dir),
        "ProfileGateWorkload",
        "--work-iters",
        str(work_iters),
    ]
    fail_cmd = [
        str(java_bin),
        fail_agent_arg,
        "-cp",
        str(classes_dir),
        "ProfileGateWorkload",
        "--work-iters",
        str(work_iters),
        "--fail",
    ]

    try:
        tier_samples = _measure_jvm_series(
            pass_cmd,
            warmup=warmup,
            iterations=iterations,
            env=env,
            runner=runner,
        )
    except RuntimeError as exc:
        return TierGateResult(
            tier=tier,
            budget_pct=budget_pct,
            metrics=None,
            zero_disk_writes_on_pass=False,
            pass_run_unexpected_files=_list_files_rel(pass_dir),
            error=str(exc),
        )

    unexpected_pass_files = _list_files_rel(pass_dir)
    zero_writes_on_pass = len(unexpected_pass_files) == 0

    fail_proc, _ = _run_checked(fail_cmd, env=env, runner=runner)
    if fail_proc.returncode == 0:
        return TierGateResult(
            tier=tier,
            budget_pct=budget_pct,
            metrics=compute_overhead_pct(baseline_samples, tier_samples),
            zero_disk_writes_on_pass=zero_writes_on_pass,
            pass_run_unexpected_files=unexpected_pass_files,
            failure_artifact_present=fail_artifact.is_file(),
            failure_artifact_path=str(fail_artifact) if fail_artifact.is_file() else None,
            error="failing workload unexpectedly exited with code 0",
        )

    artifact_present = fail_artifact.is_file()
    validation: ValidationOutcome | None = None
    if artifact_present:
        payload, load_err = _load_json_file(fail_artifact)
        if load_err is not None:
            validation = ValidationOutcome(valid=False, errors=(load_err,))
        else:
            validation = validator(payload)

    return TierGateResult(
        tier=tier,
        budget_pct=budget_pct,
        metrics=compute_overhead_pct(baseline_samples, tier_samples),
        zero_disk_writes_on_pass=zero_writes_on_pass,
        pass_run_unexpected_files=unexpected_pass_files,
        failure_artifact_present=artifact_present,
        failure_artifact_path=str(fail_artifact) if artifact_present else None,
        artifact_validation=validation,
        kill_switch_verified=True,
    )


def _materialize_tier0_project(project_dir: Path, *, work_iters: int = 15_000_000_000) -> None:
    """Write a minimal 100%-offline Gradle Java project for Tier 0 measurement."""
    project_dir.mkdir(parents=True, exist_ok=True)
    (project_dir / "settings.gradle.kts").write_text(
        'rootProject.name = "rewind-tier0-gate-workload"\n',
        encoding="utf-8",
    )
    (project_dir / "build.gradle.kts").write_text(
        textwrap.dedent(
            f"""\
            plugins {{
                java
            }}

            val steadyIters = providers.gradleProperty("steadyIters").getOrElse("{work_iters}")

            tasks.register<JavaExec>("workload") {{
                group = "verification"
                mainClass.set("demo.SteadyWorkload")
                classpath = sourceSets["main"].runtimeClasspath
                args(steadyIters)
                outputs.upToDateWhen {{ false }}
            }}

            tasks.register("failingBuild") {{
                outputs.upToDateWhen {{ false }}
                doLast {{
                    throw org.gradle.api.GradleException("Simulated Tier 0 gate build failure")
                }}
            }}
            """
        ),
        encoding="utf-8",
    )
    src_file = project_dir / "src" / "main" / "java" / "demo" / "SteadyWorkload.java"
    src_file.parent.mkdir(parents=True, exist_ok=True)
    src_file.write_text(_tier0_steady_workload_java_source(), encoding="utf-8")


def _run_tier0_gate(
    *,
    budget_pct: float,
    gradlew: Path,
    init_script: Path,
    plugin_jar: Path,
    project_dir: Path,
    warmup: int,
    iterations: int,
    env: Mapping[str, str],
    java_bin: Path | None = None,
    runner: CommandRunner | None = None,
) -> TierGateResult:
    """Measure Tier 0 Gradle build overhead, failure-only capsule, and kill switch."""
    _materialize_tier0_project(project_dir)

    base_args = [
        str(gradlew),
        "--offline",
        "--no-daemon",
        "--max-workers=2",
        "-I",
        str(init_script),
        f"-Drewind.pluginJar={plugin_jar}",
    ]
    precompile_cmd = [*base_args, "-Prewind.profile=off", "classes"]
    pre_proc, _ = _run_checked(precompile_cmd, cwd=project_dir, env=env, runner=runner)
    if pre_proc.returncode != 0:
        return TierGateResult(
            tier="tier0",
            budget_pct=budget_pct,
            metrics=None,
            zero_disk_writes_on_pass=False,
            kill_switch_verified=False,
            error=(
                f"Tier 0 precompile failed (exit={pre_proc.returncode}): "
                f"{pre_proc.stderr[-800:] or pre_proc.stdout[-800:]}"
            ),
        )

    effective_java_bin = java_bin or (
        Path(env["JAVA_HOME"]) / "bin" / "java" if "JAVA_HOME" in env else Path("java")
    )
    steady_classes_dir = project_dir / "build" / "classes" / "java" / "main"
    try:
        steady_iters = _calibrate_tier0_work_iters(
            effective_java_bin,
            steady_classes_dir,
            env,
            runner=runner,
        )
    except RuntimeError as exc:
        return TierGateResult(
            tier="tier0",
            budget_pct=budget_pct,
            metrics=None,
            zero_disk_writes_on_pass=False,
            kill_switch_verified=False,
            error=str(exc),
        )

    reports_dir = project_dir / "build" / "reports" / "rewind"
    shutil.rmtree(reports_dir, ignore_errors=True)

    baseline_cmd = [*base_args, "-Prewind.profile=off", f"-PsteadyIters={steady_iters}", "workload"]
    tier0_cmd = [*base_args, "-Prewind.profile=tier0", f"-PsteadyIters={steady_iters}", "workload"]
    fail_cmd = [*base_args, "-Prewind.profile=tier0", "failingBuild"]
    kill_switch_fail_cmd = [*base_args, "-Prewind.profile=off", "failingBuild"]

    baseline_samples: list[float] = []
    tier0_samples: list[float] = []
    try:
        for idx in range(warmup + iterations):
            b_proc, b_elapsed = _run_checked(baseline_cmd, cwd=project_dir, env=env, runner=runner)
            if b_proc.returncode != 0:
                raise RuntimeError(
                    f"Tier 0 baseline build failed (iter={idx}, exit={b_proc.returncode}): "
                    f"{b_proc.stderr[-800:] or b_proc.stdout[-800:]}"
                )
            if idx >= warmup:
                baseline_samples.append(b_elapsed)

        baseline_unexpected = _list_files_rel(reports_dir)
        shutil.rmtree(reports_dir, ignore_errors=True)

        for idx in range(warmup + iterations):
            t_proc, t_elapsed = _run_checked(tier0_cmd, cwd=project_dir, env=env, runner=runner)
            if t_proc.returncode != 0:
                raise RuntimeError(
                    f"Tier 0 passing build failed (iter={idx}, exit={t_proc.returncode}): "
                    f"{t_proc.stderr[-800:] or t_proc.stdout[-800:]}"
                )
            if idx >= warmup:
                tier0_samples.append(t_elapsed)
    except RuntimeError as exc:
        return TierGateResult(
            tier="tier0",
            budget_pct=budget_pct,
            metrics=None,
            zero_disk_writes_on_pass=False,
            pass_run_unexpected_files=_list_files_rel(reports_dir),
            kill_switch_verified=False,
            error=str(exc),
        )

    tier0_unexpected = _list_files_rel(reports_dir)
    all_unexpected = tuple(sorted(set(baseline_unexpected) | set(tier0_unexpected)))
    zero_writes_on_pass = len(all_unexpected) == 0

    metrics = compute_overhead_pct(baseline_samples, tier0_samples)

    # 1. Verify failing build under tier0 emits a valid capsule-v1.json
    shutil.rmtree(reports_dir, ignore_errors=True)
    fail_proc, _ = _run_checked(fail_cmd, cwd=project_dir, env=env, runner=runner)
    if fail_proc.returncode == 0:
        return TierGateResult(
            tier="tier0",
            budget_pct=budget_pct,
            metrics=metrics,
            zero_disk_writes_on_pass=zero_writes_on_pass,
            pass_run_unexpected_files=all_unexpected,
            failure_artifact_present=False,
            kill_switch_verified=False,
            error="Tier 0 failingBuild task unexpectedly exited with code 0",
        )

    capsule_file = reports_dir / "capsule-v1.json"
    artifact_present = capsule_file.is_file()
    validation: ValidationOutcome | None = None
    if artifact_present:
        payload, load_err = _load_json_file(capsule_file)
        if load_err is not None:
            validation = ValidationOutcome(valid=False, errors=(load_err,))
        else:
            validation = validate_capsule_v1(payload)

    # 2. Verify kill-switch (-Prewind.profile=off) suppresses capsule even on a failing build
    shutil.rmtree(reports_dir, ignore_errors=True)
    ks_proc, _ = _run_checked(kill_switch_fail_cmd, cwd=project_dir, env=env, runner=runner)
    kill_switch_verified = (
        ks_proc.returncode != 0
        and len(baseline_unexpected) == 0
        and not capsule_file.exists()
        and len(_list_files_rel(reports_dir)) == 0
    )

    return TierGateResult(
        tier="tier0",
        budget_pct=budget_pct,
        metrics=metrics,
        zero_disk_writes_on_pass=zero_writes_on_pass,
        pass_run_unexpected_files=all_unexpected,
        failure_artifact_present=artifact_present,
        failure_artifact_path=str(capsule_file) if artifact_present else None,
        artifact_validation=validation,
        kill_switch_verified=kill_switch_verified,
    )


def build_json_report(
    *,
    tiers: Sequence[str],
    warmup: int,
    iterations: int,
    budgets_pct: Mapping[str, float],
    sketch_sample_rate: int,
    results: Sequence[TierGateResult],
    evaluation: GateEvaluation,
) -> dict[str, Any]:
    """Serialize gate measurements and pass/fail evaluation into a JSON-ready dict."""
    tier_entries: dict[str, Any] = {}
    for res in results:
        ev = evaluation.tier_evaluations[res.tier]
        metrics = res.metrics
        validation = res.artifact_validation
        tier_entries[res.tier] = {
            "tier": res.tier,
            "passed": ev.passed,
            "budget_pct": res.budget_pct,
            "within_budget": ev.within_budget,
            "overhead_pct": round(metrics.overhead_pct, 4) if metrics else None,
            "effective_overhead_pct": round(metrics.effective_overhead_pct, 4) if metrics else None,
            "baseline_median_s": round(metrics.baseline_median_s, 6) if metrics else None,
            "baseline_mean_s": round(metrics.baseline_mean_s, 6) if metrics else None,
            "baseline_stdev_s": round(metrics.baseline_stdev_s, 6) if metrics else None,
            "baseline_samples_s": [round(x, 6) for x in metrics.baseline_samples_s] if metrics else [],
            "tier_median_s": round(metrics.tier_median_s, 6) if metrics else None,
            "tier_mean_s": round(metrics.tier_mean_s, 6) if metrics else None,
            "tier_stdev_s": round(metrics.tier_stdev_s, 6) if metrics else None,
            "tier_samples_s": [round(x, 6) for x in metrics.tier_samples_s] if metrics else [],
            "zero_disk_writes_on_pass": res.zero_disk_writes_on_pass,
            "pass_run_unexpected_files": list(res.pass_run_unexpected_files),
            "failure_artifact_present": res.failure_artifact_present,
            "failure_artifact_path": res.failure_artifact_path,
            "artifact_valid": validation.valid if validation is not None else False,
            "artifact_errors": list(validation.errors) if validation is not None else [],
            "artifact_details": dict(validation.details) if validation is not None else {},
            "kill_switch_verified": res.kill_switch_verified,
            "auto_sampled": ev.auto_sampled,
            "failure_reasons": list(ev.failure_reasons),
            "error": res.error,
        }

    return {
        "schemaVersion": "rewind-profile-overhead-gate/v1",
        "overall_passed": evaluation.overall_passed,
        "config": {
            "tiers": list(tiers),
            "warmup": warmup,
            "iterations": iterations,
            "budgets_pct": {t: budgets_pct[t] for t in tiers},
            "sketch_sample_rate": sketch_sample_rate,
        },
        "tiers": tier_entries,
        "failure_reasons": list(evaluation.failure_reasons),
    }


def format_markdown_summary(report: Mapping[str, Any]) -> str:
    """Format a compact Markdown table summarizing all evaluated tiers."""
    lines = [
        "| Tier | Overhead % | Budget % | Pass Disk Writes | Failure Artifact | Kill Switch | Auto Sampled | Verdict |",
        "| --- | ---: | ---: | --- | --- | --- | --- | --- |",
    ]
    for tier, entry in report["tiers"].items():
        oh = (
            f"{entry['overhead_pct']:+.2f}%"
            if entry["overhead_pct"] is not None
            else "N/A"
        )
        budget = f"<= {entry['budget_pct']:.2f}%"
        disk = "0 files" if entry["zero_disk_writes_on_pass"] else "LEAKED"
        artifact = "VALID" if entry["artifact_valid"] else "INVALID"
        ks = "PASS" if entry["kill_switch_verified"] else "FAIL"
        sampled = "yes" if entry["auto_sampled"] else "no"
        verdict = "PASS" if entry["passed"] else "FAIL"
        lines.append(
            f"| {tier} | {oh} | {budget} | {disk} | {artifact} | {ks} | {sampled} | {verdict} |"
        )
    overall = "PASS" if report["overall_passed"] else "FAIL"
    lines.append("")
    lines.append(f"Overall gate verdict: **{overall}**")
    if report["failure_reasons"]:
        lines.append("Failure reasons:")
        for reason in report["failure_reasons"]:
            lines.append(f"- {reason}")
    return "\n".join(lines)


def run_gate(
    *,
    tiers: Sequence[str] = ALL_TIERS,
    warmup: int = 1,
    iterations: int = 5,
    budgets_pct: Mapping[str, float] | None = None,
    sketch_sample_rate: int = 1,
    java_home: Path | None = None,
    agent_jar: Path | None = None,
    plugin_jar: Path | None = None,
    init_script: Path | None = None,
    gradlew: Path | None = None,
    repo_root: Path | None = None,
    runner: CommandRunner | None = None,
) -> dict[str, Any]:
    """Execute the overhead + persistence gate for the requested tiers and return the report."""
    selected_tiers = tuple(tiers)
    if not selected_tiers:
        raise ValueError("tiers must not be empty")
    for tier in selected_tiers:
        if tier not in ALL_TIERS:
            raise ValueError(f"Unsupported tier {tier!r}")
    if warmup < 0:
        raise ValueError("warmup must be >= 0")
    if iterations < 1:
        raise ValueError("iterations must be >= 1")
    if sketch_sample_rate < 1:
        raise ValueError("sketch_sample_rate must be >= 1")

    resolved_budgets = dict(DEFAULT_BUDGETS_PCT)
    if budgets_pct is not None:
        for k, v in budgets_pct.items():
            resolved_budgets[k] = float(v)

    root = repo_root or default_repo_root()
    resolved_java_home = java_home or find_java_home()
    env = _clean_profile_env(resolved_java_home)

    needs_jvm = any(t in ("tier1", "tier2") for t in selected_tiers)
    needs_tier0 = "tier0" in selected_tiers

    resolved_agent_jar = (
        agent_jar or find_agent_jar(repo_root=root) if needs_jvm else None
    )
    resolved_plugin_jar = (
        plugin_jar or find_plugin_jar(repo_root=root) if needs_tier0 else None
    )
    resolved_init_script = (
        init_script or find_init_script(repo_root=root) if needs_tier0 else None
    )
    resolved_gradlew = gradlew or find_gradlew(repo_root=root) if needs_tier0 else None

    tmp_dir = Path(tempfile.mkdtemp(prefix="rewind-overhead-gate-"))
    results_by_tier: dict[str, TierGateResult] = {}
    try:
        if needs_tier0:
            assert resolved_gradlew is not None
            assert resolved_init_script is not None
            assert resolved_plugin_jar is not None
            results_by_tier["tier0"] = _run_tier0_gate(
                budget_pct=resolved_budgets["tier0"],
                gradlew=resolved_gradlew,
                init_script=resolved_init_script,
                plugin_jar=resolved_plugin_jar,
                project_dir=tmp_dir / "tier0-project",
                warmup=warmup,
                iterations=iterations,
                env=env,
                java_bin=resolved_java_home / "bin" / "java",
                runner=runner,
            )

        if needs_jvm:
            assert resolved_agent_jar is not None
            java_bin = resolved_java_home / "bin" / "java"
            javac_bin = resolved_java_home / "bin" / "javac"
            src_dir = tmp_dir / "jvm-src"
            classes_dir = tmp_dir / "jvm-classes"
            src_dir.mkdir(parents=True, exist_ok=True)
            classes_dir.mkdir(parents=True, exist_ok=True)
            workload_java = src_dir / "ProfileGateWorkload.java"
            workload_java.write_text(_profile_workload_java_source(), encoding="utf-8")

            compile_proc, _ = _run_checked(
                [str(javac_bin), "-d", str(classes_dir), str(workload_java)],
                env=env,
                runner=runner,
            )
            if compile_proc.returncode != 0:
                compile_err = (
                    f"javac ProfileGateWorkload.java failed (exit={compile_proc.returncode}): "
                    f"{compile_proc.stderr.strip() or compile_proc.stdout.strip()}"
                )
                for jvm_tier in selected_tiers:
                    if jvm_tier in ("tier1", "tier2"):
                        results_by_tier[jvm_tier] = TierGateResult(
                            tier=jvm_tier,
                            budget_pct=resolved_budgets[jvm_tier],
                            metrics=None,
                            zero_disk_writes_on_pass=False,
                            error=compile_err,
                        )
            else:
                work_iters = _calibrate_jvm_work_iters(
                    java_bin,
                    classes_dir,
                    env,
                    runner=runner,
                )
                baseline_cmd = [
                    str(java_bin),
                    "-cp",
                    str(classes_dir),
                    "ProfileGateWorkload",
                    "--work-iters",
                    str(work_iters),
                ]
                baseline_samples = _measure_jvm_series(
                    baseline_cmd,
                    warmup=warmup,
                    iterations=iterations,
                    env=env,
                    runner=runner,
                )
                for jvm_tier in selected_tiers:
                    if jvm_tier in ("tier1", "tier2"):
                        results_by_tier[jvm_tier] = _run_jvm_tier_gate(
                            tier=jvm_tier,
                            budget_pct=resolved_budgets[jvm_tier],
                            java_bin=java_bin,
                            classes_dir=classes_dir,
                            agent_jar=resolved_agent_jar,
                            work_iters=work_iters,
                            baseline_samples=baseline_samples,
                            warmup=warmup,
                            iterations=iterations,
                            sketch_sample_rate=sketch_sample_rate,
                            tier_dir=tmp_dir / jvm_tier,
                            env=env,
                            runner=runner,
                        )
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)

    ordered_results = [results_by_tier[t] for t in selected_tiers]
    evaluation = evaluate_gate_results(ordered_results)
    return build_json_report(
        tiers=selected_tiers,
        warmup=warmup,
        iterations=iterations,
        budgets_pct=resolved_budgets,
        sketch_sample_rate=sketch_sample_rate,
        results=ordered_results,
        evaluation=evaluation,
    )


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    """Parse CLI arguments for the profile overhead gate."""
    parser = argparse.ArgumentParser(
        description=(
            "Measure Rewind Tier 0/1/2 profiling overhead, failure-only disk persistence, "
            "artifact schemas, and kill-switch invariants."
        )
    )
    parser.add_argument(
        "--tiers",
        default="tier0,tier1,tier2",
        help="Comma-separated subset of tiers to run (default: tier0,tier1,tier2).",
    )
    parser.add_argument(
        "--warmup",
        type=int,
        default=1,
        help="Number of warmup iterations before timing (default: 1).",
    )
    parser.add_argument(
        "--iterations",
        type=int,
        default=5,
        help="Number of timed iterations per measurement (default: 5).",
    )
    parser.add_argument(
        "--tier0-budget-pct",
        type=float,
        default=1.0,
        help="Max allowed Tier 0 overhead percentage (default: 1.0).",
    )
    parser.add_argument(
        "--tier1-budget-pct",
        type=float,
        default=2.0,
        help="Max allowed Tier 1 overhead percentage (default: 2.0).",
    )
    parser.add_argument(
        "--tier2-budget-pct",
        type=float,
        default=5.0,
        help="Max allowed Tier 2 overhead percentage (default: 5.0).",
    )
    parser.add_argument(
        "--sketch-sample-rate",
        type=int,
        default=1,
        help="Tier 2 synchronization sketch sampleRate (default: 1).",
    )
    parser.add_argument(
        "--java-home",
        default=None,
        help="Optional JDK home directory (auto-detected if omitted).",
    )
    parser.add_argument(
        "--agent-jar",
        default=None,
        help="Optional path to rewind-agent-all.jar (auto-detected if omitted).",
    )
    parser.add_argument(
        "--plugin-jar",
        default=None,
        help="Optional path to rewind-gradle-plugin*.jar (auto-detected if omitted).",
    )
    parser.add_argument(
        "--init-script",
        default=None,
        help="Optional path to rewind-profile-init.gradle.kts (auto-detected if omitted).",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit only the JSON summary report to stdout.",
    )
    parser.add_argument(
        "--json-out",
        default=None,
        help="Optional path to write the JSON report.",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help=(
            "Exit non-zero if any tier fails failure-only persistence, artifact validation, "
            "kill-switch check, or exceeds its overhead budget."
        ),
    )
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    """Run the profile overhead gate CLI."""
    args = parse_args(argv)
    try:
        tiers = parse_tiers(args.tiers)
    except ValueError as exc:
        raise SystemExit(str(exc)) from exc

    if args.warmup < 0:
        raise SystemExit("--warmup must be >= 0")
    if args.iterations < 1:
        raise SystemExit("--iterations must be >= 1")
    if args.sketch_sample_rate < 1:
        raise SystemExit("--sketch-sample-rate must be >= 1")

    repo_root = default_repo_root()
    budgets = {
        "tier0": args.tier0_budget_pct,
        "tier1": args.tier1_budget_pct,
        "tier2": args.tier2_budget_pct,
    }
    needs_jvm = any(t in ("tier1", "tier2") for t in tiers)
    needs_tier0 = "tier0" in tiers

    java_home = find_java_home(args.java_home)
    agent_jar = find_agent_jar(args.agent_jar, repo_root=repo_root) if needs_jvm else None
    plugin_jar = find_plugin_jar(args.plugin_jar, repo_root=repo_root) if needs_tier0 else None
    init_script = find_init_script(args.init_script, repo_root=repo_root) if needs_tier0 else None

    report = run_gate(
        tiers=tiers,
        warmup=args.warmup,
        iterations=args.iterations,
        budgets_pct=budgets,
        sketch_sample_rate=args.sketch_sample_rate,
        java_home=java_home,
        agent_jar=agent_jar,
        plugin_jar=plugin_jar,
        init_script=init_script,
        repo_root=repo_root,
    )

    json_text = json.dumps(report, indent=2)
    if args.json_out:
        out_path = Path(args.json_out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json_text + "\n", encoding="utf-8")

    if args.json:
        print(json_text)
    else:
        print(format_markdown_summary(report))
        print()
        print(json_text)

    if args.strict and not report["overall_passed"]:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
