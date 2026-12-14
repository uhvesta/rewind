# OSS Bug-Hunt Findings Archive (December 2026)

Archived record of real concurrency, flakiness, deadlock, TOCTOU, resource-leak, and build-reproducibility bugs discovered by **Rewind (`rewindjvm` / `rewindpy`)** across **39 OSS repositories** (`uhvesta/*` forks created Dec 7–13, 2026) prior to cleaning up those temporary forks.

## Summary

- **Total OSS repositories audited:** 39 (23 JVM, 16 Python)
- **Total PRs / documented bugs archived:** 129 (72 JVM, 57 Python)

| Ecosystem | Fork (`uhvesta/*`) | Upstream | Created | PRs | Un-PR'd `fix/*` Branches |
|---|---|---|---|---:|---|
| JVM | `concurrency-limits` | `Netflix/concurrency-limits` | 2026-12-07 | 8 | `fix/servlet-async-request-lifetime` |
| JVM | `agrona` | `aeron-io/agrona` | 2026-12-10 | 7 | — |
| JVM | `failsafe` | `failsafe-lib/failsafe` | 2026-12-13 | 7 | — |
| JVM | `micrometer` | `micrometer-metrics/micrometer` | 2026-12-07 | 7 | — |
| JVM | `resilience4j` | `resilience4j/resilience4j` | 2026-12-07 | 7 | — |
| JVM | `disruptor` | `LMAX-Exchange/disruptor` | 2026-12-10 | 5 | — |
| JVM | `reactor-pool` | `reactor/reactor-pool` | 2026-12-11 | 5 | — |
| JVM | `junit-pioneer` | `junit-pioneer/junit-pioneer` | 2026-12-13 | 4 | — |
| JVM | `okio` | `lysine-dev/okio` | 2026-12-10 | 4 | — |
| JVM | `retrofit` | `lysine-dev/retrofit` | 2026-12-13 | 4 | — |
| JVM | `context-propagation` | `micrometer-metrics/context-propagation` | 2026-12-11 | 2 | — |
| JVM | `eureka` | `Netflix/eureka` | 2026-12-07 | 2 | `fix/snapshot` |
| JVM | `hollow` | `Netflix/hollow` | 2026-12-10 | 2 | — |
| JVM | `dgs-framework` | `Netflix/dgs-framework` | 2026-12-09 | 1 | `fix/basetype-for-source`, `fix/fix-controller-advice`, `fix/programmatic-resolver-instrumentation`, `fix/rename-server-webexchange-context-filter`, `fix/subscription`, `fix/subscription-query`, `fix/user-defined-objectprovider`, `fix/2030`, `fix/2059`, `fix/2208`, `fix/2358-batchloaderregistry-dispatch`, `fix/2371-invocationtargetexception` |
| JVM | `JCTools` | `JCTools/JCTools` | 2026-12-13 | 1 | — |
| JVM | `ktor` | `ktorio/ktor` | 2026-12-07 | 1 | — |
| JVM | `mongo-java-driver` | `mongodb/mongo-java-driver` | 2026-12-09 | 1 | — |
| JVM | `sdk-java` | `temporalio/sdk-java` | 2026-12-08 | 1 | `fix/omes-docker-sdk-pat`, `fix/schedule-interceptor-list-race`, `fix/schedule-interceptor-visibility`, `fix/sticky-worker-shutdown-race`, `fix/temporal-customizer-ordering` |
| JVM | `spring-security` | `spring-projects/spring-security` | 2026-12-09 | 1 | — |
| JVM | `tracing` | `micrometer-metrics/tracing` | 2026-12-07 | 1 | — |
| JVM | `zuul` | `Netflix/zuul` | 2026-12-07 | 1 | `fix/strip-x-forwarded-host` |
| JVM | `caffeine` | `ben-manes/caffeine` | 2026-12-13 | 0 | — |
| JVM | `commons-lang` | `apache/commons-lang` | 2026-12-13 | 0 | — |
| Python | `aiosqlite` | `omnilib/aiosqlite` | 2026-12-13 | 7 | — |
| Python | `anyio` | `agronholm/anyio` | 2026-12-13 | 6 | — |
| Python | `aiofiles` | `Tinche/aiofiles` | 2026-12-13 | 5 | — |
| Python | `apscheduler` | `agronholm/apscheduler` | 2026-12-09 | 5 | — |
| Python | `tenacity` | `jd/tenacity` | 2026-12-13 | 5 | — |
| Python | `urllib3` | `urllib3/urllib3` | 2026-12-11 | 5 | — |
| Python | `pykka` | `jodal/pykka` | 2026-12-07 | 4 | — |
| Python | `client_python` | `prometheus/client_python` | 2026-12-11 | 3 | — |
| Python | `python-diskcache` | `grantjenks/python-diskcache` | 2026-12-13 | 3 | — |
| Python | `watchdog` | `gorakhargosh/watchdog` | 2026-12-10 | 3 | — |
| Python | `websockets` | `python-websockets/websockets` | 2026-12-13 | 3 | — |
| Python | `cachetools` | `tkem/cachetools` | 2026-12-13 | 2 | — |
| Python | `httpx` | `encode/httpx` | 2026-12-13 | 2 | — |
| Python | `janus` | `aio-libs/janus` | 2026-12-13 | 2 | — |
| Python | `httpcore` | `encode/httpcore` | 2026-12-12 | 1 | — |
| Python | `kombu` | `celery/kombu` | 2026-12-10 | 1 | — |

## JVM Repositories

### `Netflix/concurrency-limits` (fork `uhvesta/concurrency-limits`, 8 PRs)

#### #1 — Fix nanosecond-to-second unit conversion in LifoBlockingLimiterTest#adaptWhenLimitDecreases
- **Branch:** `fix/lifo-blocking-limiter-test-duration-unit` -> `main` | **State:** `open` | **Date:** 2026-12-07

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes an inverted `TimeUnit` conversion in `LifoBlockingLimiterTest#adaptWhenLimitDecreases` (`concurrency-limits-core/src/test/java/com/netflix/concurrency/limits/limiter/LifoBlockingLimiterTest.java:114`).

## Root Cause
`adaptWhenLimitDecreases` computes:
```java
long duration = TimeUnit.SECONDS.toMillis(System.nanoTime() - start);
Assert.assertTrue("Duration = " + duration, duration >= 1);
```
Passing nanoseconds into `TimeUnit.SECONDS.toMillis(...)` multiplies nanoseconds by `1000` instead of converting nanoseconds to seconds, making `duration >= 1` pass trivially even if `acquire()` returns immediately without blocking for the configured 1-second backlog timeout.

## Fix
Use `TimeUnit.NANOSECONDS.toSeconds(System.nanoTime() - start)` (matching `blockWhenFullAndTimeout` on line 53 of the same file).

</details>

#### #2 — Fix sub-millisecond timeout truncation in BlockingLimiter#tryAcquire
- **Branch:** `fix/blocking-limiter-subms-timeout` -> `main` | **State:** `open` | **Date:** 2026-12-07

<details>
<summary>Full PR description & root cause</summary>

### Problem
In `BlockingLimiter#tryAcquire`, `Duration.between(Instant.now(), deadline).toMillis()` truncates sub-millisecond nanoseconds toward zero:
1. If `Instant.now()` advances by >=1ns between computing `deadline` and computing `timeout`, a 50ms timeout truncates to 49ms for `lock.wait(49)`, and on wakeup with <1ms remaining, `.toMillis()` truncates to `0` and `if (timeout <= 0)` returns `Optional.empty()` before `deadline` has actually elapsed (causing `BlockingLimiterTest#testTimeout` to fail with `AssertionError: Delay was 49 millis`).
2. Checking `timeout <= 0` before `delegate.acquire(context)` can also reject an immediately-available permit if a scheduling/GC pause delays entering the synchronized block past `deadline`.

### Fix
- Attempt `delegate.acquire(context)` before checking remaining timeout.
- Check `remaining.isNegative() || remaining.isZero()` instead of truncating to whole milliseconds, and pass `(millis, nanos)` to `lock.wait(millis, nanos)`.

### Verification
- `./gradlew test --rerun-tasks --no-daemon --max-workers=2` passes across all subprojects.
- `rewindjvm check --junit --seeds 100 --jobs 2 --timeout-virtual 120s -- com.netflix.concurrency.limits.limiter.BlockingLimiterTest` passes 100/100 seeds (previously failed 13/50 seeds with `AssertionError: Delay was 49 millis` / `AssertionError`).

</details>

#### #3 — Shut down ExecutorServices in LifoBlockingLimiterTest
- **Branch:** `fix/lifo-blocking-limiter-test-executor-leak` -> `main` | **State:** `open` | **Date:** 2026-12-09

<details>
<summary>Full PR description & root cause</summary>

### Summary
Fixes two unclosed `ExecutorService` resource leaks in `LifoBlockingLimiterTest`:
1. The per-test `executor` field (`Executors.newCachedThreadPool()`, line 28) is now shut down and awaited in an `@After` `tearDown()` method.
2. The `ScheduledExecutorService` created in `unblockWhenFullBeforeTimeout()` (`Executors.newSingleThreadScheduledExecutor()`, line 64) is now shut down and awaited in a `try/finally` block.

### Verification
- Before fix: `rewind jvm check --check-resource-leaks --seeds 5 --jobs 2 -- com.netflix.concurrency.limits.limiter.LifoBlockingLimiterTest` failed 5/5 schedules with `resource_leak` at `LifoBlockingLimiterTest.java:28` and `LifoBlockingLimiterTest.java:64`.
- After fix:
  - `rewind jvm check --check-resource-leaks --seeds 50 --jobs 2 -- com.netflix.concurrency.limits.limiter.LifoBlockingLimiterTest`: 50/50 schedules passed, 0 failed.
  - `./gradlew --no-daemon --max-workers=2 :concurrency-limits-core:test --tests com.netflix.concurrency.limits.limiter.LifoBlockingLimiterTest`: `BUILD SUCCESSFUL`.

</details>

#### #4 — Use monotonic System.nanoTime() deadline and nanosecond wait precision in BlockingLimiter
- **Branch:** `fix/blocking-limiter-monotonic-deadline` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

### Root Cause
In `BlockingLimiter#tryAcquire`:
1. **Wall-clock deadline (`Instant.now()`)**: Computing `deadline = Instant.now().plus(timeout)` and remaining time via `Duration.between(Instant.now(), deadline)` depends on wall-clock time. Any NTP adjustment or wall-clock jump causes premature empty returns (forward jump) or runaway waits (backward jump). Similarly, `BlockingLimiterTest#testTimeout` measured elapsed delay with `Instant.now()`.
2. **Sub-millisecond `.toMillis()` truncation**: Truncating remaining time with `.toMillis()` drops sub-millisecond nanoseconds toward zero. If even 1ns elapses before entering the wait loop, a 50ms timeout truncates to `49ms`, and waking with `< 1ms` remaining truncates to `0ms`, returning `Optional.empty()` before `timeout` has actually elapsed (`AssertionError: Delay was 49 millis`).
3. **Timeout check before acquire**: Checking `timeout <= 0` before calling `delegate.acquire(context)` skips an immediately-available permit if the caller was delayed before entering `synchronized (lock)`.

### Impact
- Under clock jumps (`--clock-chaos`), `BlockingLimiter` either times out immediately (even on `MAX_TIMEOUT` / 1-hour limiters) or reports negative/truncated delays.
- Under exact timing or sub-millisecond timeouts, `BlockingLimiter` wakes early or skips waiting altogether.

### Fix
- Compute the deadline monotonically via `System.nanoTime() + timeout.toNanos()` in `BlockingLimiter#tryAcquire` (and measure elapsed test delay via `System.nanoTime()` in `BlockingLimiterTest`).
- Always attempt `delegate.acquire(context)` before checking `remainingNanos <= 0`.
- Wait using nanosecond precision `lock.wait(millis, nanos)` (`remainingNanos / 1_000_000L`, `(int) (remainingNanos % 1_000_000L)`).
- Add `BlockingLimiterTest#testSubMillisecondTimeout` covering sub-millisecond monotonic wait behavior.

### Verification
- **Before fix** (`rewind check --gradle-task :concurrency-limits-core:test --agent-jar "$AGENT" --strategy all --clock-chaos --seeds 30 --jobs 2 --no-cache -- com.netflix.concurrency.limits.limiter.BlockingLimiterTest`):
  - `15/30` passed, `15/30` failed (`validRuns=30`, `targetPass=15`, `targetFailure=15`), and `BlockingLimiterTest#testTimeout` failed `9/20` seeds with `AssertionError` / `Delay was 49 millis` / `Delay was -969 millis`.
- **After fix**:
  - `./gradlew :concurrency-limits-core:test --tests com.netflix.concurrency.limits.limiter.BlockingLimiterTest --no-daemon --max-workers=2 --rerun-tasks`: `BUILD SUCCESSFUL`.
  - `rewind check --gradle-task :concurrency-limits-core:test --agent-jar "$AGENT" --strategy all --clock-chaos --seeds 200 --jobs 2 --no-cache -- com.netflix.concurrency.limits.limiter.BlockingLimiterTest`: **`200/200` passed, `0` failed** (`validRuns=200`, `targetPass=200`, `targetFailure=0`).

</details>

#### #5 — Fix lost-wakeup race in LifoBlockingLimiter#tryAcquire and synchronize rejectWhenBacklogSizeReached
- **Branch:** `fix/lifo-blocking-limiter-lost-wakeup-and-test` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

### Root Cause
1. **Lost-wakeup race in `LifoBlockingLimiter#tryAcquire`**:
   `delegate.acquire(context)` (outside `lock`) and `synchronized (lock) { backlog.addFirst(event); }` are not atomic with `unblock()`, which holds `lock` while peeking `backlog` and calling `delegate.acquire(event.context)`. If a holder releases a permit (`delegate.onSuccess()` -> `unblock()`) after `tryAcquire` fails `delegate.acquire(context)` but before it enters `synchronized (lock)`, `unblock()` sees an empty `backlog` and returns, and the waiter subsequently enqueues itself into `backlog` and blocks until `backlogTimeout` expires.
2. **Timing-dependent test flake in `LifoBlockingLimiterTest#rejectWhenBacklogSizeReached`**:
   The test launched 14 async `acquire()` tasks and slept a fixed `250ms` assuming all 10 backlog waiters had already incremented `backlogCounter`. Under scheduling delays, the test thread's `acquire()` ran before the backlog reached capacity, blocking for the full 1s timeout and failing `duration < 100`.

### Impact
- Callers of `LifoBlockingLimiter#acquire` can miss concurrent permit releases and time out despite free capacity.
- `LifoBlockingLimiterTest#rejectWhenBacklogSizeReached` fails intermittently (`7/30` seeds under `--strategy all`).

### Fix
- Inside `synchronized (lock)` in `LifoBlockingLimiter#tryAcquire`, re-check `delegate.acquire(context)` before calling `backlog.addFirst(event)` and return immediately if acquired (`finally` cleanly decrements `backlogCounter`).
- Replace `TimeUnit.MILLISECONDS.sleep(250)` in `rejectWhenBacklogSizeReached()` with a `CountDownLatch` signaled when all 10 waiters have entered the backlog (`backlogTimeout` mapper is invoked only after `backlogCounter.incrementAndGet()` and `backlog.addFirst(event)`).
- Add regression test `noLostWakeupWhenPermitReleasedConcurrently()`.

### Verification
- **Before fix**:
  - `LifoBlockingLimiterTest#rejectWhenBacklogSizeReached` (`rewind check ... --strategy all --seeds 30 --jobs 2 --no-cache`): `23/30` passed, `7/30` failed (`Duration = 1000`).
  - `LifoBlockingLimiterTest#noLostWakeupWhenPermitReleasedConcurrently` (`rewind check ... --strategy all --seeds 30 --jobs 2 --no-cache`): `27/30` passed, `3/30` failed (`Lost wakeup on round ...`).
- **After fix**:
  - `./gradlew :concurrency-limits-core:test --tests com.netflix.concurrency.limits.limiter.LifoBlockingLimiterTest --no-daemon --max-workers=2 --rerun-tasks`: `BUILD SUCCESSFUL`.
  - `rewind check --gradle-task :concurrency-limits-core:test --agent-jar "$AGENT" --strategy all --seeds 200 --jobs 2 --no-cache -- com.netflix.concurrency.limits.limiter.LifoBlockingLimiterTest#rejectWhenBacklogSizeReached`: **`200/200` passed, `0` failed** (`validRuns=200`, `targetPass=200`, `targetFailure=0`).
  - `rewind check --gradle-task :concurrency-limits-core:test --agent-jar "$AGENT" --strategy all --seeds 200 --jobs 2 --no-cache -- com.netflix.concurrency.limits.limiter.LifoBlockingLimiterTest#noLostWakeupWhenPermitReleasedConcurrently`: **`200/200` passed, `0` failed** (`validRuns=200`, `targetPass=200`, `targetFailure=0`).

</details>

#### #6 — Make Gradle archives and manifest properties reproducible
- **Branch:** `fix/reproducible-gradle-jars` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes non-reproducible Gradle JAR and manifest outputs across builds and workspace paths.

## Root Cause
1. `nebula.netflixoss` (`nebula.info`) embeds volatile `Build-Date` and `Build-Date-UTC` timestamps into `META-INF/MANIFEST.MF`, `META-INF/<module>.properties`, and `build/manifest/<module>.properties` on every build.
2. `AbstractArchiveTask` (`jar`, etc.) used Gradle's default `preserveFileTimestamps = true` and `reproducibleFileOrder = false`, causing ZIP entry timestamps inside all 5 module JARs to differ across clean builds.

## Changes
- Configured `infoBroker.excludedManifestProperties.addAll('Build-Date', 'Build-Date-UTC')` when `com.netflix.nebula.info-broker` is applied.
- Enabled `preserveFileTimestamps = false` and `reproducibleFileOrder = true` on all `AbstractArchiveTask` instances in `build.gradle`.

## Verification
### Before
- `rewind verify-cache --dir . --gradle-arg='-Dorg.gradle.workers.max=2' -- jar`: FAILED (`verdict=not_reproducible`, 94/104 identical outputs; all 5 module JARs and `build/manifest/*.properties` differed).
- `rewind audit-relocatability --dir . --gradle-arg='-Dorg.gradle.workers.max=2' -- jar`: FAILED (`verdict=not_relocatable`, 10/104 differing outputs).
- `rewind diff-artifacts` confirmed `content_changed` in `META-INF/MANIFEST.MF` & `META-INF/concurrency-limits-core.properties` (`Build-Date`, `Build-Date-UTC`) plus 78 ZIP entry timestamp differences.

### After
- `rewind verify-cache --dir . --gradle-arg='-Dorg.gradle.workers.max=2' -- jar`: PASSED (`verdict=relocatable`, 104/104 identical outputs, `FROM-CACHE` hits verified).
- `rewind audit-relocatability --dir . --gradle-arg='-Dorg.gradle.workers.max=2' -- jar`: PASSED (`verdict=relocatable`, 104/104 identical outputs).
- `rewind verify-config-cache --dir . --rerun-tasks --gradle-arg='--max-workers=2' -- jar`: PASSED (cold/warm 20/20 tasks, 0 problems).
- `rewind check-build --dir . --seeds 10 --output-file concurrency-limits-core/build/libs/concurrency-limits-core-0.6.0-SNAPSHOT.jar --gradle-arg=--max-workers=2 -- jar`: PASSED (10/10 seeds, 1 output variant).
- `./gradlew check --max-workers=2`: PASSED across all modules.

</details>

#### #7 — Fix CAS mutation race in ImmutablePercentileSampleWindow
- **Branch:** `fix/percentile-sample-window-cas-race` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a lock-free CAS mutation race and single-sample low-percentile index underflow in `ImmutablePercentileSampleWindow`.

## Root Cause
1. `SampleWindow` is documented as immutable for use inside `WindowedLimit`'s `AtomicReference<SampleWindow>` via `sample.updateAndGet(current -> current.addSample(...))`.
2. Previously, `ImmutablePercentileSampleWindow` shared a single mutable `AtomicLongArray observedRtts` across all snapshots in a window and wrote `observedRtts.set(sampleCount, rtt)` **inside `addSample()` before the `AtomicReference` CAS committed**.
3. Under concurrent `addSample` / `WindowedLimit.onSample` calls, a thread that stalled between `observedRtts.set(k, rtt)` and the CAS overwrote slot `k` (destroying an already-committed sample), failed the CAS, and retried at a later index `k'`, duplicating its own sample and losing the overwritten sample. Concurrent `WindowedLimit` window rollovers (`getAndSet` + `getTrackedRttNanos`) could also observe partially mutated array slots.
4. Additionally, `getTrackedRttNanos()` computed `zeroBasedRttIndex = (int) Math.round(sampleCount * percentile) - 1`, which evaluates to `-1` (`ArrayIndexOutOfBoundsException`) when `sampleCount == 1` and `percentile < 0.5`.

## Changes
- Replaced the shared mutable `AtomicLongArray` with a persistent immutable `SampleNode` chain in `ImmutablePercentileSampleWindow`, ensuring O(1) immutable `addSample()` transitions with zero shared mutable state across CAS retries or snapshots.
- Clamped `zeroBasedRttIndex` in `getTrackedRttNanos()` to `[0, sampleCount - 1]`.
- Added regression tests in `ImmutablePercentileSampleWindowTest` (`concurrentAddSampleDoesNotLoseMaxRtt`, `addSampleDoesNotMutatePriorSnapshot`, `singleSampleLowPercentileDoesNotThrow`).

## Verification
### Before
- `rewind check --strategy all --seeds 30 --jobs 2 -- com.netflix.concurrency.limits.limit.window.ImmutablePercentileSampleWindowTest#concurrentAddSampleDoesNotLoseMaxRtt`: FAILED 3/30 schedules (`AssertionError: expected:<400> but was:<300>`, run `a45a9ca7aa97cbae`, deciding step 116 at `ImmutablePercentileSampleWindow.java:61`).
- `rewind prove a45a9ca7aa97cbae`: `verdict=PROVEN_CAUSAL` (single schedule switch at step 116).

### After
- `rewind prove --verify`: `verdict=FIXED` (`27/27` valid runs, 0 failed).
- `rewind check --strategy all --seeds 200 --jobs 2 -- com.netflix.concurrency.limits.limit.window.ImmutablePercentileSampleWindowTest#concurrentAddSampleDoesNotLoseMaxRtt`: `200/200` distinct schedules passed, `0` failed (all 3 previously failing seeds re-run and passed).
- `./gradlew :concurrency-limits-core:check --max-workers=2`: `BUILD SUCCESSFUL`.

</details>

#### #8 — Fix concurrent limit overshoot and delay-slot race in AbstractPartitionedLimiter
- **Branch:** `fix/partitioned-limiter-acquire-race` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a check-then-act concurrency race in `AbstractPartitionedLimiter.acquire` that allowed concurrent callers to overshoot the global limit and partition limit, as well as a check-then-act race on `maxDelayedThreads` and a constructor-ordering NPE guard in `onNewLimit`.

## Root Cause
1. In `AbstractPartitionedLimiter.acquire(ContextT)`, `getInflight() >= getLimit()` was checked without atomically claiming an inflight slot; `inFlight` was only incremented later inside `AbstractLimiter.createListener()`. Under concurrent `acquire` calls, multiple threads simultaneously observed `getInflight() < getLimit()`, entered the `else` branch calling unbounded `partition.acquire()`, and all incremented `inFlight` — overshooting both the partition limit and the global limit.
2. `AbstractPartitionedLimiter.acquire` also performed an unsynchronized check-then-act `delayedThreads.get() < maxDelayedThreads` before `delayedThreads.incrementAndGet()`, allowing more than `maxDelayedThreads` threads to sleep concurrently.
3. `AbstractLimiter` registers `this::onNewLimit` in the superclass constructor before `AbstractPartitionedLimiter.partitions` is initialized, so `onNewLimit` should guard against `partitions == null`.

## Changes
- Added `incrementAndGetInflight()`, `decrementInflight()`, and `createListener(int, Runnable)` in `AbstractLimiter` so `AbstractPartitionedLimiter` can atomically check `(getInflight(), getLimit(), partition)` and update `(inFlight, partition.busy)` under `acquireLock` while keeping `TimeUnit.MILLISECONDS.sleep` and `limitAlgorithm.onSample` outside the lock.
- Replaced the `delayedThreads` check-then-act with a lock-free CAS helper `tryAcquireDelaySlot()`.
- Guarded `partitions != null` in `AbstractPartitionedLimiter.onNewLimit`.
- Added `AbstractPartitionedLimiterTest#concurrentAcquireDoesNotOvershootGlobalLimit` regression test.

## Verification
### Before
- `rewind check --strategy all --seeds 30 --jobs 2 -- com.netflix.concurrency.limits.limiter.AbstractPartitionedLimiterTest#concurrentAcquireDoesNotOvershootGlobalLimit`: FAILED 3/30 schedules (`AssertionError: Concurrent inflight exceeded global limit: maxActive=4`, run `9ec98703110b532c`, step 300).

### After
- `rewind check --strategy all --seeds 200 --jobs 2 -- com.netflix.concurrency.limits.limiter.AbstractPartitionedLimiterTest#concurrentAcquireDoesNotOvershootGlobalLimit`: `200/200` distinct schedules passed, `0` failed (all 3 previously failing seeds re-run and passed).
- `./gradlew :concurrency-limits-core:check --max-workers=2`: `BUILD SUCCESSFUL`.

</details>

- **Un-PR'd `fix/*` branches:** `fix/servlet-async-request-lifetime`

### `aeron-io/agrona` (fork `uhvesta/agrona`, 7 PRs)

#### #1 — Fix HighResolutionTimer enable/disable race, test-order pollution, and reproducible build/input contracts
- **Branch:** `fix/high-resolution-timer-and-reproducible-build` -> `master` | **State:** `open` | **Date:** 2026-12-10

<details>
<summary>Full PR description & root cause</summary>

Discovered and verified with Rewind's deterministic concurrency, counterfactual proof (`rewind prove`), artifact diff, and Gradle input-tracing tools.

### Bugs Fixed
1. **`HighResolutionTimer.java` enable/disable race**: `enable()` configured daemon/name after `THREAD.compareAndSet(null, t)` and before `t.start()`; a concurrent `disable()` calling `t.interrupt()` on an unstarted `NEW` thread is a JVM no-op, leaving `t` sleeping for `Long.MAX_VALUE` while `THREAD` is `null`. Fixed by configuring `t` before CAS and guarding `run()` with `if (THREAD.get() == Thread.currentThread())`.
2. **`HighResolutionTimerTest.java` test-order pollution**: `shouldBeThreadSafe()` and `shouldBeThreadSafeWhenToggling()` left `HighResolutionTimer.isEnabled() == true`, breaking `shouldEnableHighResolutionTimers()` under reordered execution (`rewind prove`: `PROVEN_PERTURBATION_CAUSAL` -> `FIXED` after adding `@BeforeEach`/`@AfterEach` `disable()`).
3. **Non-reproducible `UnsafeApi.class` bytecode (`build.gradle`)**: ByteBuddy defaulted to `withRandomSuffix()` (`addressSize$original$<random>`), causing `agrona.jar` to differ on every build (`rewind check-build` + `rewind diff-artifacts`). Fixed with `suffix = 'agrona'` (consecutive builds now produce identical SHA-256 `1a36c2cab1e1ab83ff26d782caa2d3c63a903c4ac5465d954a43cf538be712b5`, 0 diffs).
4. **Undeclared task inputs & missing `byteBuddy` dependencies (`build.gradle`)**: `-Prewind.traceTaskIo=true` caught 20 undeclared file reads in `:agrona:generatePrimitiveSpecialisations` and `-Prewind.auditConfigLeaks=true` caught missing `:agrona:byteBuddy` dependencies in `:agrona-benchmarks` and `:agrona-concurrency-tests`.

### Verification
- `rewind prove --verify` on both `7149848d` and `9320bbc1`: `verdict=FIXED`
- `rewind check --strategy all --seeds 200 -- org.agrona.concurrent.HighResolutionTimerTest`: 200/200 passed (and 200/200 with `--test-order-seed 2`)
- `rewind diff-artifacts` across two `:agrona:jar --rerun-tasks` builds: `identical` (313 entries, 0 diffs)
- Uninstrumented `./gradlew test javadoc assemble`: `BUILD SUCCESSFUL`

</details>

#### #2 — Use providers.exec for Zig version check to support Gradle configuration cache
- **Branch:** `fix/gradle-config-cache-zig-exec` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

### Root Cause
In `build.gradle` (`project(':agrona-native-lib')`), `systemZigMatches` checks the system Zig version using Groovy's `['zig', 'version'].execute()`, which spawns an external process directly during configuration/value evaluation. Under Gradle 9 `--configuration-cache`, this violates the configuration-cache external-process restriction (`External process started 'zig version'`), discarding the configuration cache entry and failing the build.

### Impact
- `./gradlew :agrona:testClasses --configuration-cache` fails with `Configuration cache problems found in this build` (3 problems, `external process started 'zig version'` at `build.gradle:297`).

### Fix
- Replace `['zig', 'version'].execute()` with Gradle's configuration-cache-safe `providers.exec` (`ignoreExitValue = true`), invoking via `sh -c 'zig version'` (or `cmd /c zig version` on Windows) so a missing `zig` binary on `PATH` yields a non-zero exit code instead of a `ProcessOutputValueSource` startup exception.
- Derive `systemZigMatches` from `systemZigExec.result.zip(systemZigExec.standardOutput.asText)` checking `result.exitValue == 0 && stdout.trim() == zigVersion`, with `.orElse(false)`.

### Verification
- **Before fix**:
  - `./gradlew :agrona:testClasses --configuration-cache --no-daemon --max-workers=2`: **FAILED** (`Configuration cache entry discarded with 3 problems` — `External process started 'zig version'` at `build.gradle:297`).
- **After fix**:
  - Cold run (`rm -rf .gradle/configuration-cache && ./gradlew :agrona:testClasses --configuration-cache --no-daemon --max-workers=2`): **`BUILD SUCCESSFUL`**, `Configuration cache entry stored.` (0 problems).
  - Warm run (`./gradlew :agrona:testClasses --configuration-cache --no-daemon --max-workers=2`): **`BUILD SUCCESSFUL`**, `Reusing configuration cache.` / `Configuration cache entry reused.` (0 problems).
  - Verified both with `zig` on `PATH` and with `zig` absent from `PATH` (`PATH=/usr/bin:/bin`): both cold and warm runs pass with 0 configuration-cache problems.

</details>

#### #3 — Fix race dropping newly constructed ShutdownSignalBarrier during signalAll()
- **Branch:** `fix/shutdown-signal-barrier-clear-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a concurrency race in `ShutdownSignalBarrier` where a barrier constructed concurrently with `signalAll()` (or the JVM shutdown hook) could be silently dropped from `BARRIERS` without being signaled.

## Root Cause
`ShutdownSignalBarrier.signalAndClearAll()` previously performed two non-atomic operations on `BARRIERS` (`CopyOnWriteArrayList`):
1. `final Object[] barriers = BARRIERS.toArray();`
2. `BARRIERS.clear();`

If another thread executed `new ShutdownSignalBarrier()` (`BARRIERS.add(this)`) between `toArray()` and `clear()`, the newly constructed barrier was excluded from the `barriers` snapshot AND removed by `clear()`. Neither the in-flight `signalAll()` nor any subsequent `signalAll()` (or shutdown hook) would ever signal it, causing `await()` to hang.

## Fix
- Synchronize `BARRIERS` registration (`add`), removal (`remove` / `signal`), and snapshot-and-clear (`signalAndClearAll`) under `synchronized (BARRIERS)` (using an `ArrayList`), while keeping `waitLatch.countDown()` and `signalHandler.onSignal()` outside the lock so callbacks cannot deadlock.
- Add regression test `ShutdownSignalBarrierTest#shouldNotLoseBarrierConstructedConcurrentlyWithSignalAll`.

## Rewind & Test Verification
- **Before fix (`rewind check --strategy exhaustive --max-preemptions 2 --seeds 100`)**: `99 passed, 1 failed` (`run 47c103c874932cee`), localized at `ShutdownSignalBarrier.java:129` racing between `BARRIERS.toArray()` (`line 214`) and `BARRIERS.clear()` (`line 215`). `rewind prove` reported `verdict=PROVEN_CAUSAL` (single schedule switch at step 18).
- **After fix**:
  - `rewind prove --verify`: `verdict=FIXED` (`targetPass=11, targetFailure=0`)
  - `rewind check --strategy exhaustive --max-preemptions 2 --seeds 200 --no-cache`: `200 passed, 0 failed` (`valid=200`, 95% CI upper bound `< 1.5%`)
  - `rewind check --strategy all --seeds 200 --no-cache`: `200 passed, 0 failed` (`valid=200`, 95% CI upper bound `< 1.5%`)
  - Uninstrumented `./gradlew :agrona:test --tests org.agrona.concurrent.ShutdownSignalBarrierTest --max-workers=2`: `BUILD SUCCESSFUL`

</details>

#### #4 — Fix concurrent timestamp race in DistinctErrorLog.record()
- **Branch:** `fix/distinct-error-log-timestamp-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a concurrency race in `DistinctErrorLog.record(Throwable)` where concurrent error logging could record `lastObservationTimestamp < firstObservationTimestamp` or overwrite a newer `lastObservationTimestamp` with a stale timestamp.

## Root Cause
`DistinctErrorLog.record(Throwable)` previously:
1. Sampled `timestampMs = clock.time()` **before** acquiring `synchronized (this)`.
2. Updated `OBSERVATION_COUNT_OFFSET` and `LAST_OBSERVATION_TIMESTAMP_OFFSET` **after** releasing `synchronized (this)`.

When two threads concurrently called `record(...)` for the same distinct error:
- Thread 1 could sample `t = 1` before `synchronized (this)`.
- Thread 2 could sample `t = 2`, enter `synchronized (this)` first, create the observation (`firstObservationTimestamp = 2`), exit `synchronized (this)`, and write `lastObservationTimestamp = 2`.
- Thread 1 would then enter `synchronized (this)`, find Thread 2's observation, exit `synchronized (this)`, and overwrite `lastObservationTimestamp` with `1`.

This leaves `lastObservationTimestamp < firstObservationTimestamp` and causes `ErrorLogReader.read(..., sinceTimestamp)` to miss errors logged at later timestamps.

## Fix
- Move `clock.time()` sampling and the `OBSERVATION_COUNT_OFFSET` / `LAST_OBSERVATION_TIMESTAMP_OFFSET` buffer updates inside the `synchronized (this)` block in `DistinctErrorLog.record(Throwable)`.
- Add regression test `DistinctErrorLogTest#shouldNotRecordOutOfOrderLastObservationTimestampConcurrently`.

## Rewind & Test Verification
- **Before fix (`rewind check --strategy all --seeds 30 --no-cache`)**: `23 passed, 7 failed` (`run 1917823665ed7681`, `expected: <2> but was: <1>`). `rewind prove` reported `verdict=PROVEN_CAUSAL` (single schedule switch at step 135 between `DistinctErrorLog.java:178` and `UnsafeBuffer.java:461`).
- **After fix**:
  - `rewind prove --verify`: `verdict=FIXED` (`targetPass=15, targetFailure=0`)
  - `rewind check --strategy all --seeds 200 --no-cache`: `200 passed, 0 failed` (including all 7 previously failing seeds; `valid=200`, 95% CI upper bound `< 1.5%`)
  - Uninstrumented `./gradlew :agrona:test --tests org.agrona.concurrent.errors.DistinctErrorLogTest --max-workers=2`: `BUILD SUCCESSFUL`

</details>

#### #5 — Wait for in-progress close when AgentRunner.close() is called concurrently
- **Branch:** `fix/agent-runner-concurrent-close` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a concurrency race in `AgentRunner.close(int, Consumer<Thread>)` where a concurrent `close()` caller could observe `TOMBSTONE` and return immediately while the runner thread was still executing `doWork()` / `agent.onClose()` and `isClosed()` was still `false`.

## Root Cause
`AgentRunner.close(...)` checks `if (isClosed) return;`, sets `isRunning = false`, and atomically swaps `this.thread` with `TOMBSTONE`.
- The first caller receives the runner `Thread` (or `null` if never started) and blocks until `agent.onClose()` and runner termination finish.
- If a second thread calls `close(...)` concurrently before `isClosed` becomes `true`, `this.thread.getAndSet(TOMBSTONE)` returns `TOMBSTONE`, neither `null == thread` nor `TOMBSTONE != thread` matches, and the second caller returns immediately while the agent is still running or closing.

## Fix
- Add a `closeLatch` (`CountDownLatch(1)`) released in `finally` once the winning `close(...)` caller finishes `agent.onClose()` (when `null == thread`) or `thread.join(...)` (when `TOMBSTONE != thread`).
- Concurrent `close(...)` callers that observe `TOMBSTONE` await `closeLatch` (preserving interrupt status, while skipping the wait if invoked re-entrantly from `startedThread` or `closingThread` to avoid self-deadlock).
- Add regression test `AgentRunnerTest#shouldWaitForRunnerToCloseWhenCloseIsCalledConcurrently`.

## Rewind & Test Verification
- **Before fix (`rewind check --strategy all --seeds 30 --no-cache`)**: `7 passed, 23 failed` (`run 9fbce153bc620a23`, `expected: <true> but was: <false>`). `rewind prove` reported `verdict=PROVEN_CAUSAL` (single schedule switch at step 216 where `T3` returned from `AgentRunner.java:325` and observed `isClosed == false` at `AgentRunner.java:154` while `T2` was still blocked in `thread.join` at `AgentRunner.java:300`).
- **After fix**:
  - `rewind prove --verify`: `verdict=FIXED` (`targetPass=21, targetFailure=0`, complete decision manifest)
  - `rewind check --strategy all --seeds 200 --no-cache`: `200 passed, 0 failed` (including all 23 previously failing seeds; `valid=200`, 95% CI upper bound `< 1.5%`)
  - Uninstrumented `./gradlew :agrona:test --tests 'org.agrona.concurrent.*' --max-workers=2`: `BUILD SUCCESSFUL`

</details>

#### #6 — Fix concurrent TOCTOU race in IoUtil.ensureDirectoryExists()
- **Branch:** `fix/ioutil-ensure-directory-exists-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fixes a time-of-check-to-time-of-use (TOCTOU) race in `IoUtil.ensureDirectoryExists(File, String)` (`agrona/src/main/java/org/agrona/IoUtil.java:187-196`).

### Root Cause
When two threads concurrently invoke `IoUtil.ensureDirectoryExists(dir, label)` for a non-existent directory:
1. Both threads observe `!directory.exists() == true` (`IoUtil.java:189`).
2. Thread A invokes `directory.mkdirs()` (`IoUtil.java:191`), creating the directory and returning `true`.
3. Thread B invokes `directory.mkdirs()`, which returns `false` because the directory now already exists, causing Thread B to throw `IllegalArgumentException("could not create ... directory: ...")` even though the directory exists.

### Rewind Reproduction Evidence
- **Baseline**: `4/30` failing schedules on `IoUtilTest#ensureDirectoryExistsShouldSucceedWhenCalledConcurrently` (first failure: seed 11, run `21b68c908e083c17`).
- **Bisected deciding step**: `step 13` at `org/agrona/IoUtil.java:189` (passing fork at step 12: run `a158482905fc261d`). `rewind where 21b68c908e083c17 --step 13` confirmed `T1` at `IoUtil.java:191` while `T0` passed `IoUtil.java:189` and raced into `mkdirs()`.

### Fix
Re-check `!directory.isDirectory()` when `directory.mkdirs()` returns `false`:
```java
if (!directory.mkdirs() && !directory.isDirectory())
```
This tolerates concurrent directory creation by another thread/process while still throwing `IllegalArgumentException` if creation genuinely failed or a non-directory file exists at that path.

## Verification
- **Rewind proof (`--seeds 200`, Wave E)**: `4/4` previously failing schedules passed -> **`200/200` passed (`valid=200`, `0` failed, `unmanaged=0`, 95% CI < 1.5%)**.
- **Uninstrumented Gradle suite**: `./gradlew :agrona:test --no-daemon --max-workers=2` — **BUILD SUCCESSFUL**.

</details>

#### #7 — Defer clearing DynamicCompositeAgent add/remove slots until lifecycle hooks complete
- **Branch:** `fix/dynamic-composite-agent-completion-visibility` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fixes a premature completion-visibility race in `DynamicCompositeAgent.add(Agent)` and `DynamicCompositeAgent.remove(Agent)` (`agrona/src/main/java/org/agrona/concurrent/DynamicCompositeAgent.java:301-342`).

### Root Cause
Both `add()` and `remove()` called `addAgent.setRelease(null)` / `removeAgent.setRelease(null)` at the **start** of the method — *before* invoking `agent.onStart()` / `agent.onClose()` and *before* updating the `agents` array:
- A control thread polling `hasAddAgentCompleted()` could observe `true` before `agent.onStart()` had finished or `agent` had been added to `agents`.
- A control thread polling `hasRemoveAgentCompleted()` could observe `true` before `agent.onClose()` had executed or `agent` had been removed from `agents`, allowing the caller to touch or release agent resources concurrently with `onClose()`.

### Rewind Reproduction Evidence
- **`hasAddAgentCompletedShouldOnlyReturnTrueAfterOnStartCompletes`**:
  - Baseline: `2/30` failing schedules (seed 2, run `ed0e2d9564ee357a`), bisected to `decidingStep = 40` (passing fork at step 39: run `170bf157edb7d901`). `rewind where ed0e2d9564ee357a --step 40` confirmed `T0` observed `addAgent.get() == null` at `DynamicCompositeAgent.java:258` while `T1` had not finished `agent.onStart()`.
- **`hasRemoveAgentCompletedShouldOnlyReturnTrueAfterOnCloseCompletes`**:
  - Baseline: `16/30` failing schedules (seed 1, run `e0cf2ae61ec559e3`), bisected to `decidingStep = 37` (passing fork at step 36: run `e98d69f2e82beaec`). `rewind where e0cf2ae61ec559e3 --step 37` confirmed `T0` observed `removeAgent.get() == null` at `DynamicCompositeAgent.java:298` while `T1` was still in `ArrayUtil.remove` before calling `agent.onClose()`.

### Fix
Move `addAgent.setRelease(null)` and `removeAgent.setRelease(null)` into `finally` blocks executed *after* `agent.onStart()` + `agents = ArrayUtil.add(...)` and *after* `agent.onClose()` + `agents = newAgents`. This preserves slot clearing on exceptions while guaranteeing release-acquire happens-before visibility of `onStart()`/`onClose()` completion to callers of `hasAddAgentCompleted()` / `hasRemoveAgentCompleted()`.

## Verification
- **Rewind proof (`--seeds 200`, Wave E)**:
  - `DynamicCompositeAgentTest#hasAddAgentCompletedShouldOnlyReturnTrueAfterOnStartCompletes`: `2/30` failed -> `2/2` previously failing schedules passed -> **`200/200` passed (`valid=200`, `0` failed, `unmanaged=0`, 95% CI < 1.5%)**.
  - `DynamicCompositeAgentTest#hasRemoveAgentCompletedShouldOnlyReturnTrueAfterOnCloseCompletes`: `16/30` failed -> `16/16` previously failing schedules passed -> **`200/200` passed (`valid=200`, `0` failed, `unmanaged=0`, 95% CI < 1.5%)**.
- **Uninstrumented Gradle suite**: `./gradlew :agrona:test --no-daemon --max-workers=2` — **BUILD SUCCESSFUL**.

</details>

### `failsafe-lib/failsafe` (fork `uhvesta/failsafe`, 7 PRs)

#### #1 — Fix check-then-act race on recorded flag in AsyncExecutionImpl
- **Branch:** `fix/async-execution-recorded-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Fixes an unsynchronized check-then-act race on `volatile boolean recorded` in `AsyncExecutionImpl.complete()` and `AsyncExecutionImpl.record(R, Throwable)`.
- Previously, `Assert.state(!recorded, ...)` and `recorded = true;` were executed outside `synchronized (future)`, allowing two concurrent callers (e.g., `recordResult`/`recordException` or `complete` + `record`) to both observe `recorded == false`, both pass the guard without throwing `IllegalStateException`, and invoke `executeAsync()` / `complete(...)` concurrently.
- Moves `Assert.state(!recorded, ...)` and `recorded = true;` inside `synchronized (future)` in both `complete()` and `record(R, Throwable)` (`recordResult` and `recordException` delegate to `record(R, Throwable)`).
- Adds concurrent regression tests `shouldThrowOnConcurrentRecord` and `shouldThrowOnConcurrentCompleteAndRecord` in `AsyncExecutionTest`.

## Rewind & Test Verification
- **Before fix** (`AsyncExecutionRaceRepro` under `rewind check --strategy starve --seeds 30`):
  - Failure rate: **1 / 30** (`validRuns: 30`, `passed: 29`, `failed: 1`, `seed: 24`, `runId: dbf62803a5240489`)
  - `decidingStep`: `108` (`MEM_READ` on `dev/failsafe/AsyncExecutionImpl.recorded` at `AsyncExecutionImpl.java:89`, diverging at step `109`)
  - `eventHash`: `sha256:d9ce00c2daf5a173850a86a6b97fc23e462b75fc3efd6c80662d56ce9714cb9a`
- **After fix** (`AsyncExecutionRaceRepro` compiled against fixed `core/target/classes`):
  - `rewind check --strategy starve --seeds 200 --jobs 2`: **0 / 200 failures** (`validRuns: 200`, `passed: 200`, `failed: 0`, `zeroStepRuns: 0`)
  - `rewind check --strategy all --seeds 200 --jobs 2`: **0 / 200 failures** (`validRuns: 200`, `passed: 200`, `failed: 0`, `zeroStepRuns: 0`)
- **Uninstrumented suite**:
  - `mvn -pl core test`: `Tests run: 308, Failures: 0, Errors: 0, Skipped: 0`

</details>

#### #2 — Fix BulkheadImpl deadlock and permit leaks on timeout/cancellation
- **Branch:** `fix/bulkhead-deadlock-and-permit-leaks` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a lock-order inversion deadlock in `BulkheadImpl.releasePermit()` and permit leaks when bulkhead permit acquisition times out, is interrupted, or is cancelled concurrently with `releasePermit()`.

## Root Cause
1. **Lock-order inversion deadlock (`BulkheadImpl` <-> `FailsafeFuture`)**:
   `BulkheadImpl.releasePermit()` was `synchronized` and called `future.complete(null)` while still holding the `BulkheadImpl` monitor lock. Completing `acquireFuture` synchronously invokes downstream `whenComplete` callbacks (`BulkheadExecutor.preExecuteAsync` -> `PolicyExecutor.applyAsync` -> `Functions.toAsync` -> `FailsafeFuture.setCancelFn`), which acquire the `FailsafeFuture` monitor. Concurrently, an async execution calling `AsyncExecutionImpl.record` acquires the `FailsafeFuture` monitor first and invokes `BulkheadExecutor.onSuccess` / `onFailure` -> `BulkheadImpl.releasePermit()`, producing an AB-BA deadlock.
2. **Permit leaks on timeout, interruption, and concurrent cancellation**:
   - `BulkheadImpl.acquirePermit()` and `BulkheadImpl.tryAcquirePermit(Duration)` did not cancel the queued `CompletableFuture` on `TimeoutException` or `InterruptedException`, leaving the abandoned future in `FutureLinkedList` to consume a subsequent `releasePermit()`.
   - `BulkheadExecutor.preExecuteAsync()` did not check `error == null` in `acquireFuture.whenComplete` and did not release the permit if `promise` had already been completed by timeout or outer cancellation when `acquireFuture` succeeded.
   - `FutureLinkedList.pollFirst()` did not clear `tail` when emptying the list or clear unlinked `previous`/`next` pointers.

## Reproduction & Verification
- **Before (Rewind `check`)**: `BulkheadTest#testPermitAcquiredAfterWait` deadlocked in **10/30 seeds** (e.g., run `18cf4337372764d7`, deciding step 1303, deadlock cycle `BulkheadImpl` -> `FailsafeFuture` -> `BulkheadImpl`).
- **After (Rewind `check` with 200 seeds)**:
  - `BulkheadTest#testPermitAcquiredAfterWait`: **200/200 passed, 0 failed** across 200 distinct schedules (including all 10 previously failing seeds).
  - `BulkheadTest#testConcurrentAsyncTimeoutAndReleaseDoesNotLeakPermit`: **50/50 passed, 0 failed**.
- **Uninstrumented Maven test suite**: `mvn -pl core test` passed (308/308 tests, 0 failures).

</details>

#### #3 — Fix DelegatingScheduler cancel race and post-completion thread interruption
- **Branch:** `fix/delegating-scheduler-cancel-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes cancellation races in `DelegatingScheduler.ScheduledCompletableFuture` where `cancel(true)` could return `true` and interrupt the `ForkJoinPool` worker thread after the scheduled task had already completed its promise, and where `delegate` assignment / task start could race with `cancel()`.

## Root Cause
1. **Post-completion `cancel(true)` returning `true` and interrupting worker**:
   `ScheduledCompletableFuture.cancel(boolean)` called `boolean result = super.cancel(mayInterruptIfRunning)`, but did not return `false` when `super.cancel(...)` returned `false` (i.e., when `promise` was already completed or cancelled). If the underlying `ForkJoinTask` delegate was still inside its `finally` block (`DelegatingScheduler.java:145-150`), `result = delegate.cancel(mayInterruptIfRunning)` overwrote `false` with `true`, and `forkJoinPoolThread.interrupt()` still fired on the worker thread after the task had already completed its result.
2. **`delegate` assignment and task start races**:
   - `promise.delegate = es.submit(...)` and `promise.delegate = delayer().schedule(...)` were written without synchronization, racing with `cancel()` and allowing `schedule()` to overwrite a `delegate` already updated by the delayer callback.
   - `completingCallable` did not check `promise.isCancelled()` before recording `forkJoinPoolThread` and executing `callable.call()`.
3. **Timing-dependent sleep in `DelegatingSchedulerTest.shouldNotInterruptAlreadyDoneTask`**:
   Replaced `Thread.sleep(100)` (which flaked under Rewind `sleep-sweep` `[starve]` and hid the post-completion cancel race) with deterministic `future1.get()` plus a check that the `ForkJoinPool` worker thread is not left interrupted.

## Reproduction & Verification
- **Before (Rewind `sleep-sweep` & `check`)**:
  - `DelegatingSchedulerTest#shouldNotInterruptAlreadyDoneTask` failed under `sleep-sweep` `[starve]` (run `8f6b095055e62636-2`) and failed **19/30 seeds** with `future1.get()` (run `ed479b3413a4cac1`, deciding step 33 at `DelegatingScheduler.java:88`).
- **After (Rewind `check` with 200 seeds & `sleep-sweep`)**:
  - `DelegatingSchedulerTest`: **200/200 passed, 0 failed** across 200 distinct schedules (including all 19 previously failing seeds).
  - `DelegatingSchedulerTest` `sleep-sweep`: **0 flipping sites**.
- **Uninstrumented Maven test suite**: `mvn -pl core test` passed (0 failures).

</details>

#### #4 — Await future completion instead of sleeping in FailsafeFutureTest
- **Branch:** `fix/failsafe-future-test-sleep-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Replaces the fixed `Thread.sleep(200)` in `FailsafeFutureTest.shouldNotCancelCompletedFuture()` with deterministic `future.get(5, TimeUnit.SECONDS)`.

## Root Cause
`FailsafeFutureTest.shouldNotCancelCompletedFuture()` relied on `Thread.sleep(200)` before asserting `assertTrue(future.isDone())` and `assertFalse(future.cancel(true))`. If the executor thread is delayed past 200 ms under CPU load, `future.isDone()` is still `false` and the test fails.

## Reproduction & Verification
- **Before (Rewind `sleep-sweep`)**: Failed under `[starve]` perturbation (run `528b711bfbe0b5cc`, `timing_margin margin_ns=200000000`, `AssertionError: expected [true] but found [false]` at `FailsafeFutureTest.java:75`).
- **After (Rewind `check` with 200 seeds & `sleep-sweep`)**:
  - `FailsafeFutureTest#shouldNotCancelCompletedFuture`: **200/200 passed, 0 failed** across 200 distinct schedules.
  - `FailsafeFutureTest#shouldNotCancelCompletedFuture` `sleep-sweep`: **0 sleep sites, 0 flipping sites**.
- **Uninstrumented Maven test**: `mvn -pl core test -Dtest=FailsafeFutureTest` passed (3/3 tests, 0 failures).

</details>

#### #5 — Prevent stale CircuitState transitions and HalfOpenState permit leaks
- **Branch:** `fix/circuit-breaker-stale-state-transition` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Root Cause

Two related concurrency races occur when threads hold a reference to a `CircuitState` instance that has already been superseded by a newer state transition:

1. **Stale `OpenState` / `CircuitState` transition bypasses fresh cooldown delay**:
   In `OpenState#tryAcquirePermit()`, when the delay elapses, two threads can both observe `System.nanoTime() - startTime >= delayNanos` on the same `OpenState` instance. Thread 1 calls `breaker.halfOpen()`, acquires the half-open permit, executes, fails, and transitions the breaker to a **new** `OpenState` with a fresh cooldown delay. Thread 2 then resumes and calls `breaker.halfOpen()`, whose `transitionTo` only checks `!getState().equals(State.HALF_OPEN)`. Because the breaker is in `State.OPEN` (the *new* `OpenState`), Thread 2 immediately transitions the newly opened breaker back to `HALF_OPEN`, firing a second `onHalfOpen` event and bypassing the cooldown delay. (Similarly, stale `ClosedState` or `HalfOpenState` instances could trigger transitions after already being replaced.)

2. **Superseded `HalfOpenState#releasePermit()` leaks an extra permit**:
   In `CircuitState#recordFailure()` / `#recordSuccess()`, `checkThreshold()` runs before `releasePermit()`. When `checkThreshold()` transitions `HalfOpenState` to `OPEN` or `CLOSED`, `releasePermit()` still unconditionally increments `HalfOpenState#permittedExecutions` on the now-superseded `HalfOpenState`. A concurrent thread still executing `HalfOpenState#tryAcquirePermit()` on that stale reference can observe the incremented permit and acquire it even though the circuit breaker has already transitioned to `OPEN`.

## Fix

- Add a `volatile boolean superseded` flag to `CircuitState`, set inside `synchronized (this)` in `CircuitBreakerImpl#transitionTo` immediately after `state.set(...)` succeeds (so throwing from `computeDelay` never marks the active state superseded).
- Pass the originating `CircuitState` into `CircuitBreakerImpl#transitionTo` from `OpenState`, `ClosedState`, and `HalfOpenState`, ignoring state-originated transitions if `expectedState.superseded` is already `true`.
- In `HalfOpenState`, guard both `tryAcquirePermit()` and `releasePermit()` with `!superseded` so superseded `HalfOpenState` instances never release or grant additional permits.
- Add concurrent regression test `CircuitBreakerTest#shouldNotReopenHalfOpenFromStaleOpenState`.

## Verification

- **Before fix (Rewind deterministic schedule search)**:
  - Primary race (`OpenState` stale transition): `12/50` failing schedules (`AssertionError: expected [1] but found [2]`), `decidingStep = 128` (`CircuitBreakerImpl.java:162 monitor.enter`, ordering predicate score `1.000`).
  - Secondary race (`HalfOpenState#releasePermit()`): `1/200` failing schedule caught during post-fix sweep, `decidingStep = 170` (`T1` executes `permittedExecutions.incrementAndGet()` at `HalfOpenState.java:39` while `T2` is at `HalfOpenState.java:34`).
- **After fix (Rewind)**: `0/200` failures (`200/200` valid distinct schedules passed under `--strategy all --seeds 200`, including replaying all 13 previously failing seeds).
- **Uninstrumented suite**: `mvn -T 1 -pl core test` passed completely.

</details>

#### #6 — Synchronize RateLimiterExecutor#preExecuteAsync on FailsafeFuture to close cancel race
- **Branch:** `fix/rate-limiter-async-cancel-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Root Cause

Unlike `TimeoutExecutor#applyAsync` and `RetryPolicyExecutor#handleAsync`, `RateLimiterExecutor#preExecuteAsync` did not synchronize on `FailsafeFuture` or check `future.isDone()` before reserving a permit, scheduling `permitWaitFuture`, and calling `future.setCancelFn(...)`:

```java
Future<?> permitWaitFuture = scheduler.schedule(() -> {
  promise.complete(ExecutionResult.none());
  return null;
}, waitNanos, TimeUnit.NANOSECONDS);

future.setCancelFn(this, (mayInterrupt, cancelResult) -> {
  promise.complete(cancelResult);
  permitWaitFuture.cancel(mayInterrupt);
});
```

When `future.cancel(...)` (or an outer policy cancellation) executes concurrently before `future.setCancelFn(...)` runs:
1. `FailsafeFuture#cancel` runs `cancelDependencies(...)` and clears `cancelFunctions` before `RateLimiterExecutor` has registered its cancel callback.
2. `RateLimiterExecutor` then registers its cancel callback onto the already-cancelled future (leaving `permitWaitFuture` uncancelled).
3. When `waitNanos` elapses, `permitWaitFuture` completes `promise` with `ExecutionResult.none()`, causing `PolicyExecutor#applyAsync` to invoke the user supplier even though the `CompletableFuture` was already cancelled.

## Fix

- Guard `RateLimiterExecutor#preExecuteAsync` with `synchronized (future)` and return `promise.complete(null)` immediately if `future.isDone()` (avoiding both permit leaks and uncancelled scheduled permit waits).
- Add concurrent regression test `RateLimiterTest#shouldNotExecuteSupplierWhenCancelledDuringAsyncPermitWait`.

## Verification

- **Before fix (Rewind deterministic schedule search)**: `16/50` failing schedules (`AssertionError: Retry attempt should not execute after future was cancelled expected [1] but found [2]`), `decidingStep = 756` (`T0` enters `FailsafeFuture#cancel` before `T3` calls `FailsafeFuture#setCancelFn` at `FailsafeFuture.java:164`, leaving `permitWaitFuture` active so `T4` fires 200ms later and runs attempt 2).
- **After fix (Rewind)**: `0/200` failures (`200/200` valid distinct schedules passed under `--strategy all --seeds 200`, including replaying all 16 previously failing seeds).
- **Uninstrumented suite**: `mvn -T 1 -pl core test` passed completely.

</details>

#### #7 — Synchronize FallbackExecutor#applyAsync on FailsafeFuture and guard null cancel result
- **Branch:** `fix/fallback-async-cancel-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Root Cause

In `FallbackExecutor#applyAsync`:

1. **Unsynchronized async fallback scheduling & cancel-fn registration race**:
   After invoking `failedAttemptHandler.handle(...)`, `FallbackExecutor` scheduled `scheduledFallback = scheduler.schedule(callable, 0, TimeUnit.NANOSECONDS)` and called `future.setCancelFn(...)` **without** synchronizing on `future` or re-checking `future.isDone()`. If `future.cancel(true)` executed concurrently during `failedAttemptHandler` or between `scheduler.schedule(...)` and `future.setCancelFn(...)`, `FailsafeFuture#cancel` cleared `cancelFunctions` before the fallback's cancel callback was registered, leaving `scheduledFallback` uncancelled so the fallback executed even after `future.cancel(true)` returned `true`.

2. **NullPointerException on cancellation result in `thenCompose`**:
   When `FailsafeFuture#cancel` invokes registered cancel functions, it passes `cancelResult = null`. `FallbackExecutor` completed `promise.complete(null)` and then unconditionally ran `promise.thenCompose(ss -> postExecuteAsync(execution, ss, scheduler, future))`, passing `null` into `PolicyExecutor#postExecuteAsync` -> `isFailure(null)` -> `result.isNonResult()` (`NullPointerException`).

## Fix

- Guard async fallback scheduling and `future.setCancelFn(...)` with `synchronized (future)` and return `ExecutionResult.nullFuture()` immediately if `future.isDone()` (also check `future.isDone()` before sync fallback and at the start of the scheduled fallback `callable`).
- Guard `promise.thenCompose` against `ss == null` by returning `ExecutionResult.nullFuture()`.
- Add concurrent regression test `FallbackTest#shouldNotRunAsyncFallbackAfterFutureCancelled`.

## Verification

- **Before fix (Rewind deterministic schedule search)**: `17/50` failing schedules (`AssertionError: Async fallback should not execute after future.cancel(true) returned`), `decidingStep = 257` (ordering predicate `DelegatingScheduler.java:146 before FailsafeFuture.java:86`, score `1.000`, `P(fail|order) = 0.00 vs 1.00`).
- **After fix (Rewind)**: `0/200` failures (`200/200` valid distinct schedules passed under `--strategy all --seeds 200`, including replaying all previously failing seeds).
- **Uninstrumented suite**: Full `mvn -T 1 -pl core test` and `FallbackTest` / `FallbackBuilderTest` passed.

</details>

### `micrometer-metrics/micrometer` (fork `uhvesta/micrometer`, 7 PRs)

#### #1 — Fix 4 concurrency races in micrometer-core (MeterRegistry, StepValue, TimeWindowMax, StepFunctionCounter)
- **Branch:** `fix/micrometer-core-concurrency-races` -> `main` | **State:** `open` | **Date:** 2026-12-07

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes four production-code concurrency races in `micrometer-core` discovered and verified with `rewindjvm`:

1. **`MeterRegistry` (`MeterRegistry.java`)** — check-then-act race between `getOrCreateMeter` and `Config.meterFilter`:
   - `getOrCreateMeter` reads `filters` via `mapId(originalId)` before acquiring `meterMapLock`; concurrently `Config.meterFilter` checks `meterMap.isEmpty()` before insertion and appends to `filters`, leaving an unfiltered meter permanently cached in `meterMap` / `preFilterIdToMeterMap`.
   - **Repro (`--strategy pct --seeds 50`)**: 48 passed, 2 failed (`decidingStep = 346`, 10/10 identical replay, passing fork at step 345).
   - **Fix**: Update `filters` under `synchronized (meterMapLock)`, re-check `filters.length` inside `meterMapLock` in `getOrCreateMeter`, and use concurrent collections for `preFilterIdToMeterMap` / `stalePreFilterIds`.
   - **Post-fix**: **200/200 passed**.

2. **`StepValue` (`StepValue.java`)** — torn step rollover in `rollCount`:
   - `rollCount` advances `lastInitPos` via `compareAndSet` *before* writing `previous`, allowing a concurrent `poll()` to skip `rollCount` and observe stale `previous` (`0L` instead of `42L`).
   - **Repro (`--strategy random --seeds 50`)**: 21 passed, 29 failed (`decidingStep = 263`).
   - **Fix**: Double-checked `synchronized (this)` in `rollCount` writing `previous` before `lastInitPos.set(stepTime)`, and `synchronized` on `_closingRollover()`.
   - **Post-fix**: **200/200 passed**.

3. **`TimeWindowMax` (`TimeWindowMax.java`)** — lost update during rotation:
   - `rotate()` returns early when `rotatingUpdater.compareAndSet(this, 0, 1)` fails, allowing concurrent `record(...)` to write into `ringBuffer` right before the rotating thread clears `bufferItem.set(0)` (wiping `500.0` to `0.0`).
   - **Repro (`--strategy random --seeds 50`)**: 48 passed, 2 failed (`decidingStep = 275`).
   - **Fix**: Double-checked `synchronized (this)` in `rotate()`.
   - **Post-fix**: **200/200 passed**.

4. **`StepFunctionCounter` (`StepFunctionCounter.java`)** — unsynchronized read-compute-add double counting in `count()`:
   - Concurrent `count()` calls read the same `prevLast`, evaluate `f.applyAsDouble`, and both add the delta to `count.getCurrent()` (`10.0` instead of `5.0`).
   - **Repro (`--strategy random --seeds 50`)**: 32 passed, 18 failed (`decidingStep = 313`, passing fork at step 312).
   - **Fix**: Synchronize `StepFunctionCounter.count()`.
   - **Post-fix**: **200/200 passed**.

## Verification
- All 4 regression tests pass **200/200** schedules under `rewindjvm check`.
- Standard Gradle test suite `./gradlew :micrometer-core:test` passed on `MeterRegistryTest`, `StepValueTest`, `StepCounterTest`, `StepTimerTest`, `StepFunctionCounterTest`, `StepMeterRegistryTest`, `TimeWindowMaxTest`, `CompositeMeterRegistryTest`, and `PushMeterRegistryTest`.

</details>

#### #2 — Fix async observation stop race in GrpcCoroutinesTest
- **Branch:** `fix/grpc-coroutines-test-race` -> `main` | **State:** `open` | **Date:** 2026-12-07

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Fix a client/server concurrency race in `GrpcCoroutinesTest` (`micrometer-core`).
- `ObservationGrpcServerCall.close(status, trailers)` sends the gRPC response to the client before `ObservationGrpcServerCallListener.onComplete()` runs `observation.stop()` on the server thread to populate `context.contextualName`.
- Previously, `GrpcCoroutinesTest` read `echoServiceCoroutine.lastObservation.context.contextualName` immediately after `stub.unaryRpc(request)` returned, racing with `observation.stop()` (similar to the race already guarded against in `GrpcObservationTest`).
- Wait deterministically via a `CountDownLatch` in an `ObservationHandler.onStop` hook and mark `lastObservation` `@Volatile`.

## Verification
- Reproduced failure on `0/30` PCT schedules and `0/10` random schedules under `rewindjvm check`.
- Verified fix with `rewindjvm check --junit --seeds 200 --jobs 2`: `200/200` schedules passed.
- Verified `./gradlew --no-daemon --max-workers=2 :micrometer-core:spotlessCheck :micrometer-core:test --tests io.micrometer.core.instrument.kotlin.binder.grpc.GrpcCoroutinesTest` passes.

</details>

#### #3 — Make lastScheduledPublishStartTime volatile in PushMeterRegistry
- **Branch:** `fix/volatile-last-scheduled-publish-start-time` -> `main` | **State:** `open` | **Date:** 2026-12-12

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a Java Memory Model (JMM) data race / stale-read bug on `PushMeterRegistry.lastScheduledPublishStartTime` that can cause `StepMeterRegistry.close()` to duplicate-publish an already-published step.

## Root Cause
- `PushMeterRegistry.lastScheduledPublishStartTime` (`PushMeterRegistry.java:40`) is written by the scheduled publisher thread inside `publishSafelyOrSkipIfInProgress()` and read without synchronization by the closing thread inside `StepMeterRegistry.close()` -> `shouldPublishDataForLastStep()` -> `getLastScheduledPublishStartTime()` **before** `isPublishing()` or `waitForInProgressScheduledPublish()` is checked.
- Unlike sibling `StepMeterRegistry.lastMeterRolloverStartTime` (already `volatile`), `lastScheduledPublishStartTime` lacked `volatile`, so under JLS §17.4.5 there is no happens-before edge (allowing stale reads of `0L` or 64-bit word tearing on 32-bit JVMs).

## Rewind Evidence (Pre-Fix)
- **Command:** `rewind check --all-deterministic --seeds 30 --jobs 2 -- io.micrometer.core.instrument.step.StepMeterRegistryTest#finalPushHasPartialStep`
- **Failure rate:** `4/30` seeds failed (`26 passed, 4 failed`, 0 aborts/env/harness errors): `AssertionError: Expected size: 1 but was: 2 in: [1.0, 2.0]`
- **Localization (`rewind where 08add998 --step 2219`):** `decidingStep = 2219` showing `diag.data_race` (T0 READ vs T1 WRITE) and `chaos.stale_read` on `lastScheduledPublishStartTime` (`stale=0 actual=60001 writer=T1`).
- **Counterfactual proof (`rewind prove 08add998`):** `verdict=PROVEN_PERTURBATION_CAUSAL`, `causeKind=single_perturbation`, `necessityProven=true`, `sufficiencyProven=true`, `passReplayedIdentical=true`, `failReplayedIdentical=true`.

## Verification (Post-Fix)
- **Counterfactual proof verification (`rewind prove --verify step-proof.json`):** `verdict=FIXED` (`targetPass=2, targetFailure=0`).
- **200-seed deterministic check (`rewind check --all-deterministic --seeds 200 --jobs 2 --no-cache`):** `200/200` passed, `0` failed (`valid=200`, 95% CI upper bound `< 1.5%`, `ci95_ub=0.0149`).
- **Uninstrumented Gradle test suite:** `./gradlew :micrometer-core:test --tests StepMeterRegistryTest --tests PushMeterRegistryTest --no-daemon --max-workers=2` -> `BUILD SUCCESSFUL`.

</details>

#### #4 — Clean up MapContextAccessor from global ContextRegistry in ObservationThreadLocalAccessorTests
- **Branch:** `fix/observation-thread-local-accessor-test-cleanup` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a non-idempotent test state leak in `ObservationThreadLocalAccessorTests` discovered via `rewind unleash` on `:micrometer-observation:test`.

## Root Cause
`ObservationThreadLocalAccessorTests.beforeAll()` registers `mapContextAccessor` into the singleton `ContextRegistry.getInstance()` without removing it in `@AfterAll`. Running the test class twice in the same JVM (or alongside another test registering a `Map` `ContextAccessor`) fails in `ContextRegistry.registerContextAccessor(ContextRegistry.java:68)`:
```
java.lang.IllegalArgumentException: Found an already registered accessor (io.micrometer.observation.contextpropagation.ObservationThreadLocalAccessorTests.MapContextAccessor) reading java.util.Map when trying to add accessor (...) reading java.util.Map
```

## Fix
Remove `mapContextAccessor` from `ContextRegistry.getInstance()` in `@AfterAll`.

## Rewind & Test Verification
- **Before (`rewind unleash` / `rewind check --seed 0 --seeds 1`):** `0 passed, 1 failed` (run `56fa135ef9278c98`, `where` at step 0).
- **After (`rewind check --seeds 200 --jobs 2 --no-cache`):** `200 schedules (200 distinct, jvm): 200 passed, 0 failed` (95% CI: failure rate < 1.5%, previously failing seed 0 re-run passed).
- **Uninstrumented Gradle suite & formatting:** `./gradlew :micrometer-observation:testClasses :micrometer-observation:checkFormatTest :micrometer-observation:test --tests 'io.micrometer.observation.contextpropagation.ObservationThreadLocalAccessorTests' --rerun-tasks --max-workers=2 --no-daemon` passed.

</details>

#### #5 — Fix concurrent double-counting race in StepFunctionTimer
- **Branch:** `fix/step-function-timer-concurrent-accumulate` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a production concurrency bug in `StepFunctionTimer.accumulateCountAndTotal()` where concurrent calls to `count()` and/or `totalTime()` double-count both `count` and `total`.

### Root Cause
`accumulateCountAndTotal()` performs an unsynchronized check-read-compute-add sequence on `lastUpdateTime`, `lastCount`, `lastTime`, `count`, and `total`:
- Two threads concurrently observe `clock.monotonicTime() - lastUpdateTime > 1e6`.
- Both read the same `prevLastCount` / `prevLastTime`, evaluate `countFunction` / `totalTimeFunction`, overwrite `lastCount` / `lastTime`, and add the full delta to the `LongAdder` / `DoubleAdder` twice.

### Reproduction & Verification (Rewind)
- **Pre-fix (`--strategy random --seeds 50`)**: **49/50 failed** (`AssertionFailedError: expected: 100.0 but was: 200.0`).
- **Root cause pinpointed via `rewind where 53aa17b3a738893b --step 53`**: `decidingStep = 53` at `StepFunctionTimer.java:101`, right after both `T1` (step 51) and `T2` (step 52) read the stale `StepFunctionTimer.lastTime` before either updated it (`passing fork at step 52`).
- **Fix**: Double-checked `synchronized (this)` in `accumulateCountAndTotal()` using local `newCount` / `newTime` variables so `lastCount`, `lastTime`, `count`, `total`, and `lastUpdateTime` are updated atomically without lock contention on the fast path.
- **Post-fix (`--strategy random --seeds 200`)**: **200/200 passed** (`valid=200`, all 49 previously failing seeds pass).
- **Uninstrumented Gradle test suite**: `./gradlew :micrometer-core:test --tests io.micrometer.core.instrument.step.StepFunctionTimerTest` passed.

</details>

#### #6 — Fix torn step rollover race in StepTuple2
- **Branch:** `fix/step-tuple2-torn-rollover` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a production concurrency bug in `StepTuple2.rollCount()` and `_closingRollover()` (backing `StepTimer`, `StepDistributionSummary`, and `StepFunctionTimer`) where concurrent calls to `poll1()` / `poll2()` at a step boundary observe stale or torn previous-step values.

### Root Cause
`rollCount(long now)` advances `lastInitPos` via `compareAndSet(lastInit, stepTime)` *before* writing `t1Previous` and `t2Previous`. A concurrent caller entering `poll1()` or `poll2()` observes `lastInit == stepTime`, skips the rollover block, and reads the stale `t1Previous` / `t2Previous` from the prior step (or an inconsistent half-updated tuple). Similarly, `_closingRollover()` sets `lastInitPos` to `Long.MAX_VALUE` before updating `t1Previous` and `t2Previous`.

### Reproduction & Verification (Rewind)
- **Pre-fix (`--strategy random --seeds 50`)**: **10/50 failed** (`AssertionFailedError: expected: 100.0 but was: 0.0`).
- **Root cause pinpointed via `rewind where 473ffbeb1cc7dc7a --step 47`**: `decidingStep = 47` at `StepTuple2.java:103` (`getfield t2Previous`), right after `T2` skipped `rollCount` at `StepTuple2.java:66` (step 43) while `T1` had not yet finished publishing `t2Previous` at `StepTuple2.java:72` (`passing fork at step 46`).
- **Fix**: Double-checked `synchronized (this)` in `rollCount()` that writes `t1Previous` and `t2Previous` *before* publishing `lastInitPos.set(stepTime)`, and `synchronized` on `_closingRollover()` writing `t1Previous` and `t2Previous` before `lastInitPos.set(Long.MAX_VALUE)`.
- **Post-fix (`--strategy random --seeds 200`)**: **200/200 passed** (`valid=200`, all 10 previously failing seeds pass).
- **Uninstrumented Gradle test suite**: `./gradlew :micrometer-core:test --tests StepTimerTest --tests StepDistributionSummaryTest --tests StepFunctionTimerTest` passed.

</details>

#### #7 — Fix lost-sample race during rotation in AbstractTimeWindowHistogram
- **Branch:** `fix/time-window-histogram-rotate-race` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a production concurrency bug in `AbstractTimeWindowHistogram.rotate()` (backing `TimeWindowFixedBoundaryHistogram` and `TimeWindowPercentileHistogram`) where samples recorded concurrently with a window rotation can be wiped out, or concurrent snapshots can observe an unrotated stale histogram.

### Root Cause
`rotate()` used an early-return CAS guard (`if (!rotatingUpdater.compareAndSet(this, 0, 1)) return;`). When a second thread entered `recordLong()` / `recordDouble()` / `takeSnapshot()` while another thread was rotating:
- `rotate()` returned early instead of waiting for the in-progress rotation to complete.
- The recording thread proceeded to write its new sample into `ringBuffer[currentBucket]` before the rotating thread executed `resetBucket(ringBuffer[currentBucket])`, permanently losing the sample.
- In addition, `lastRotateTimestampMillis` was updated inside the loop before `resetAccumulatedHistogram()` completed.

### Reproduction & Verification (Rewind)
- **Pre-fix (`--strategy random --seeds 50`)**: **1/50 failed** (seed 6, run `76501621421eade3`: `AssertionFailedError: Expecting actual [(0.0 at 3.0), (0.0 at 6.0)] to contain [(1.0 at 3.0), (0.0 at 6.0)]`).
- **Root cause pinpointed via `rewind where 76501621421eade3 --step 68`**: `decidingStep = 68` at `FixedBoundaryHistogram.java:54` (`T1` calling `atomic.incrementAndGet` while `T2` held `mon:6` inside `rotate()` calling `FixedBoundaryHistogram.reset()` at line 47; `passing fork at step 67`).
- **Fix**: Replace the early-return `rotatingUpdater` CAS with double-checked `synchronized (this)` in `rotate()` and publish `lastRotateTimestampMillis` only after all buckets and the accumulated histogram have been reset.
- **Post-fix (`--strategy random --seeds 200`)**: **200/200 passed** (`valid=200`, previously failing seed 6 now passes).
- **Uninstrumented Gradle test suite**: `./gradlew :micrometer-core:test --tests TimeWindowFixedBoundaryHistogramTest --tests TimeWindowPercentileHistogramTest` passed.

</details>

### `resilience4j/resilience4j` (fork `uhvesta/resilience4j`, 7 PRs)

#### #1 — Fix unsynchronized thread race in ThreadPoolBulkheadTest
- **Branch:** `fix/threadpool-bulkhead-test-race` -> `master` | **State:** `open` | **Date:** 2026-12-07

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes unsynchronized thread races in `ThreadPoolBulkheadTest#shouldExecuteSupplierAndFailWithBulkHeadFull` and `ThreadPoolBulkheadTest#shouldExecuteCallableAndFailWithBulkHeadFull` that intermittently fail with `Expecting actual not to be null` (no `BulkheadFullException` thrown).

## Root Cause
Both tests spawn three unsynchronized threads (`first`, `second`, `third`) against a bulkhead with `maxThreadPoolSize = 1, coreThreadPoolSize = 1, queueCapacity = 1`:
- `first` submits a task sleeping 200ms, while `second` and `third` immediately submit short tasks, and the test thread calls `join(100)` on each.
- Because there is no happens-before barrier ensuring `first` has actually entered the pool before `second` and `third` submit (nor keeping `first` occupied until both have submitted), `second` or `third` can execute and finish before the remaining thread submits — so the queue never fills and `BulkheadFullException` is never thrown.

## Fix
Synchronize the test threads with two `CountDownLatch` barriers (`taskRunning` and `allowFinish`) so `second` and `third` wait until `first` is actively executing inside the bulkhead, and `first` stays occupied until `second.join()` and `third.join()` complete.

## Verification
- **Before fix (`rewindjvm check --seeds 50`)**:
  - `shouldExecuteSupplierAndFailWithBulkHeadFull`: **34 passed, 16 failed** (`decidingStep = 145`, 10/10 identical `rewindjvm replay`, passing fork at step 144).
  - `shouldExecuteCallableAndFailWithBulkHeadFull`: **34 passed, 16 failed** (`decidingStep = 145`, passing fork at step 144).
- **After fix (`rewindjvm check --seeds 200`)**:
  - `shouldExecuteSupplierAndFailWithBulkHeadFull`: **200 passed, 0 failed**.
  - `shouldExecuteCallableAndFailWithBulkHeadFull`: **200 passed, 0 failed**.
- **Standard Gradle test**: `./gradlew :resilience4j-bulkhead:test --tests "io.github.resilience4j.bulkhead.ThreadPoolBulkheadTest"` **PASSED**.

</details>

#### #2 — Fix thread race in ThreadPoolBulkheadEventPublisherTest
- **Branch:** `fix/threadpool-bulkhead-event-publisher-race` -> `master` | **State:** `open` | **Date:** 2026-12-07

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a genuine concurrency race in `ThreadPoolBulkheadEventPublisherTest.shouldConsumeOnCallRejectedEvent()` discovered via RewindJVM deterministic schedule exploration (`15/30` seeds failed before fix).

### Root Cause
1. `shouldConsumeOnCallRejectedEvent()` spawned 3 unsynchronized threads (`executeRunnable` holding the pool worker, plus two `executeCallable` submissions intended to fill the queue of capacity 1 and trigger `BulkheadFullException`). If either fast `executeCallable` thread ran and completed before the slow `executeRunnable` thread started, or before the third thread submitted, all 3 succeeded and no `BulkheadFullException` was thrown.
2. The test thread waited via an `Awaitility` counter sleep (`await().atMost(500, MILLISECONDS).until(() -> counter.incrementAndGet() >= 2)`) instead of joining the worker/submitter threads, allowing `assertThat(exception)` to execute before the rejecting thread finished.
3. Exceptions were recorded via unsynchronized `exception.initCause(e)` across threads.

### Fix
- Synchronize submission ordering with `CountDownLatch taskRunning` so the worker thread is actively occupied before the two `executeCallable` threads submit, and hold the worker via `CountDownLatch allowFinish` until both submitter threads have completed (`second.join()`, `third.join()`).
- Record caught exceptions in an `AtomicReference<Exception>` and join all threads before asserting `BulkheadFullException` and `CALL_REJECTED`.

### Verification
- `rewindjvm check --junit --seeds 200 --jobs 2 ... ThreadPoolBulkheadEventPublisherTest`: `200 schedules: 200 passed, 0 failed` (previously `15/30` failed).
- `./gradlew --no-daemon --max-workers=2 :resilience4j-bulkhead:test --rerun-tasks`: passed.

</details>

#### #3 — Fix ScheduledExecutorService thread leak in CompletionStageRetryTest
- **Branch:** `fix/completion-stage-retry-scheduler-leak` -> `master` | **State:** `open` | **Date:** 2026-12-10

<details>
<summary>Full PR description & root cause</summary>

Reproduced deterministically with Rewind (`rewind check --check-resource-leaks --seeds 20`: 20/20 leaked non-daemon scheduler threads; `--all-deterministic --seeds 100`: 38/100 failed).

### Fix
Added `@AfterEach` cleanup shutting down `CompletionStageRetryTest.scheduler` (`shutdownNow()` + `awaitTermination`).

### Verification
- `rewind check --check-resource-leaks --seeds 200`: 200/200 passed
- `rewind check --strategy all --seeds 200`: 200/200 passed
- Uninstrumented `./gradlew :resilience4j-retry:test --rerun-tasks`: 137/137 passed

</details>

#### #4 — Fix RateLimiterTest spurious-wakeup race, FixedThreadPoolBulkheadTest thread leaks, and RetryTest static sleepFunction pollution
- **Branch:** `fix/rewind-ratelimiter-bulkhead-retry-flakes` -> `master` | **State:** `open` | **Date:** 2026-12-11

<details>
<summary>Full PR description & root cause</summary>

## Summary

Three concurrency, spurious-wakeup, thread-leak, and static-state pollution bugs discovered and formally verified across `:resilience4j-ratelimiter`, `:resilience4j-bulkhead`, and `:resilience4j-retry` using Rewind (`rewind check --all-deterministic`, `--queue-delay-max-ms 50`, `--check-static-mutation`, and `rewind prove`):

1. **`RateLimiterTest#waitForPermissionWithInterruption` spurious-wakeup & timing race**
   - Mocked `acquirePermission(1)` with a single unguarded `LockSupport.parkNanos(5s)`. On a spec-legal spurious wakeup or 5s timeout under CI load, `waitForPermission` threw `RequestNotPermitted` instead of `AcquirePermissionCancelledException`, causing `ConditionTimeoutException`.
   - **Pre-fix failure rate & causal proof**: reproduced deterministically under `--spurious-wakeups`; `rewind prove --mode perturbation` → `PROVEN_PERTURBATION_CAUSAL` (`factor=spuriousWakeups`, `commonPrefixSteps=191`, `probesExecuted=5`, `necessityProven=true`, `sufficiencyProven=true`, `passReplayedIdentical=true`, `failReplayedIdentical=true`).
   - **Post-fix**: `rewind prove --verify` → `FIXED` (`2/2` passing); `200/200` distinct valid seeds passed (**95% CI: per-seed failure rate < 1.5%**).
2. **`FixedThreadPoolBulkheadTest` unclosed `ThreadPoolBulkhead` executor thread & `ThreadLocal` leaks**
   - `@BeforeEach` created two `AutoCloseable` `ThreadPoolBulkhead` pools (plus a third in `createWithDefaults()`) with no `@AfterEach` teardown, leaking worker threads and `TestThreadLocalContextHolder` state across tests.
   - **Pre-fix failure rate & causal proof**: **100% of seeds failed** under `--check-state-leak`; `rewind prove --mode perturbation` → `PROVEN_PERTURBATION_CAUSAL` (`factor=checkStateLeak`, `commonPrefixSteps=594`, `necessityProven=true`, `sufficiencyProven=true`, `passReplayedIdentical=true`, `failReplayedIdentical=true`).
   - **Post-fix**: `rewind prove --verify` → `FIXED` (`2/2` passing); `200/200` distinct valid seeds passed (**95% CI: per-seed failure rate < 1.5%**).
3. **`SupplierRetryTest`, `RunnableRetryTest`, `ConsumerRetryTest` global static `RetryImpl.sleepFunction` pollution & unclosed scheduler**
   - All three overwrote static `RetryImpl.sleepFunction` in `@BeforeEach` without restoring it in `@AfterEach`, and `SupplierRetryTest` never shut down its `ScheduledExecutorService`.
   - **Pre-fix failure rate**: **100% of seeds failed** under `--check-static-mutation`.
   - **Post-fix**: `200/200` distinct valid seeds passed on all three suites with `--all-deterministic` (**95% CI: per-seed failure rate < 1.5%**).

## Verification
- `rewind prove --verify`: `FIXED` on both proven bugs
- `rewind check --seeds 200`: `200/200` passed on all 5 test classes (95% CI: failure rate < 1.5%)
- Uninstrumented Gradle suite: `./gradlew :resilience4j-ratelimiter:test :resilience4j-bulkhead:test :resilience4j-retry:test --rerun-tasks` → **BUILD SUCCESSFUL** (16/16 tasks passed)

</details>

#### #5 — Make JAR manifest reproducible by omitting volatile Build-Date/Build-Time unless SOURCE_DATE_EPOCH is set
- **Branch:** `fix/reproducible-jar-manifest` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Remove the configuration-time `new Date()` evaluation in `publishing.gradle` that wrote volatile `Build-Date` and `Build-Time` attributes into every module's `META-INF/MANIFEST.MF`.
- Only populate `Build-Date` and `Build-Time` (in UTC, via configuration-cache-safe `providers.environmentVariable("SOURCE_DATE_EPOCH")`) when `SOURCE_DATE_EPOCH` is explicitly set.

## Root Cause
Previously, `publishing.gradle` captured `new Date()` on every Gradle invocation and injected `Build-Date` and `Build-Time` (millisecond precision) into `jar.manifest.attributes`. This caused:
1. Every module JAR to be non-reproducible across builds and workspace paths.
2. Every module's `:jar` task to be perpetually out-of-date (`Input property 'rootSpec$2$1' file .../MANIFEST.MF has changed`).

## Verification (Rewind + Gradle)
- **Before**:
  - `rewind verify-cache --dir . --json -- :resilience4j-core:jar` -> `verdict: "not_reproducible"` (`Build-Time: 11:23:35.528-0800 -> 11:25:18.747-0800` in `META-INF/MANIFEST.MF`).
  - `rewind audit-relocatability --dir . --json -- :resilience4j-core:jar` -> `verdict: "not_relocatable"`.
- **After**:
  - `rewind verify-cache --dir . --json -- :resilience4j-core:jar` -> `verdict: "relocatable"` (81/81 outputs identical, `FROM-CACHE` observed).
  - `rewind audit-relocatability --dir . --json -- :resilience4j-core:jar` -> `verdict: "relocatable"` (81/81 outputs identical).
  - `rewind verify-config-cache --dir . --rerun-tasks --gradle-arg=--max-workers=2 --gradle-arg=--no-daemon --json -- :resilience4j-core:jar` -> `passed: true`.
  - `./gradlew :resilience4j-core:jar :resilience4j-core:test --tests 'io.github.resilience4j.core.IntervalFunctionTest' --max-workers=2 --no-daemon` -> `BUILD SUCCESSFUL`, `:resilience4j-core:jar UP-TO-DATE`.

</details>

#### #6 — Fix timing-margin flakiness in CircuitBreakerStateMachineTest HALF_OPEN auto-transition tests
- **Branch:** `fix/circuitbreaker-half-open-sleep-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Replace blind `Thread.sleep(2000l)` synchronization in `CircuitBreakerStateMachineTest#circuitBreakerTransitionsToOpenAfterWaitDurationInHalfOpenState` and `#circuitBreakerTransitionsToClosedAfterWaitDurationInHalfOpenState` with a `CountDownLatch` registered on `circuitBreaker.getEventPublisher().onStateTransition(...)`.

## Root Cause
`CircuitBreakerStateMachine.HalfOpenState` schedules the `HALF_OPEN -> OPEN` / `HALF_OPEN -> CLOSED` transition asynchronously on `SchedulerFactory`'s `CircuitBreakerAutoTransitionThread`. Sleeping for 2000ms on the test thread without waiting for the transition introduces a timing-margin race under CPU/scheduler starvation where `circuitBreaker.getState()` is still `HALF_OPEN` when asserted.

## Verification (Rewind + Gradle)
- **Before** (`rewind sleep-sweep`):
  - `circuitBreakerTransitionsToOpenAfterWaitDurationInHalfOpenState`: failed `[0x]` (`7b3692be4545fdce`) and `[starve]` (`f24a2c94598bdfd2`, `timing_margin margin_ns=2000000000`, `Expecting <HALF_OPEN> to be equal to: <OPEN>`, deterministically replayed via `rewind replay f24a2c94598bdfd2`).
  - `circuitBreakerTransitionsToClosedAfterWaitDurationInHalfOpenState`: failed `[0x]` (`eb4dfe60e1257582`) and `[starve]` (`eb25e6e95103506e`, `timing_margin margin_ns=2000000000`, `Expecting <HALF_OPEN> to be equal to: <CLOSED>`).
- **After**:
  - `rewind sleep-sweep` on both methods: `status=pass discovered_sites=0 probes=0 flipping_sites=0`.
  - `rewind check --strategy all --seeds 200 --jobs 2 --no-cache` on both methods: `200 passed, 0 failed` (plus previously failing seed 3 re-ran and passed).
  - `./gradlew :resilience4j-circuitbreaker:test --tests 'io.github.resilience4j.circuitbreaker.internal.CircuitBreakerStateMachineTest' --max-workers=2 --no-daemon` -> `BUILD SUCCESSFUL`.

</details>

#### #7 — Fix lost-update race on concurrent RateLimiter config changes
- **Branch:** `fix/ratelimiter-concurrent-config-update` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a production lost-update concurrency bug in both `AtomicRateLimiter` and `SemaphoreBasedRateLimiter` when `changeTimeoutDuration(...)` and `changeLimitForPeriod(...)` are called concurrently.

### Root Cause
- **`AtomicRateLimiter.java`**: Both `changeTimeoutDuration` (lines 90-96) and `changeLimitForPeriod` (lines 104-110) read `state.get().config` and built `newConfig` *outside* `state.updateAndGet(...)`, then overwrote `currentState.config` with the stale `newConfig` inside the `UnaryOperator`. Concurrent updates silently clobbered each other.
- **`SemaphoreBasedRateLimiter.java`**: Both `changeTimeoutDuration` (lines 146-149) and `changeLimitForPeriod` (lines 157-160) performed an unsynchronized `rateLimiterConfig.get()` followed by `rateLimiterConfig.set(newConfig)`, causing the exact same lost update.

### Reproduction & Verification (Rewind)
- **`AtomicRateLimiterTest#concurrentConfigUpdatesPreserveBothChanges`**:
  - **Pre-fix (`--strategy random --seeds 50`)**: **50/50 failed** (`Expecting <1> to be equal to <42>`).
  - **Root cause pinpointed via `rewind where fe73a78b2b6cba5c --step 18`**: `decidingStep = 18` at `AtomicRateLimiter.java:104` (`atomic.get` reading stale `state` while `T1` was building its `RateLimiterConfig`; `passing fork at step 17`).
  - **Post-fix (`--strategy random --seeds 200`)**: **200/200 passed** (`valid=200`, all 50 previously failing seeds pass).
- **`SemaphoreBasedRateLimiterImplTest#concurrentConfigUpdatesPreserveBothChanges`**:
  - **Pre-fix (`--strategy random --seeds 50`)**: **50/50 failed** (`Expecting <2> to be equal to <42>`).
  - **Root cause pinpointed via `rewind where b19d045eacf6c774 --step 17`**: `decidingStep = 17` at `SemaphoreBasedRateLimiter.java:157` (`atomic.get` reading stale `rateLimiterConfig`; `passing fork at step 16`).
  - **Post-fix (`--strategy random --seeds 200`)**: **200/200 passed** (`valid=200`, all 50 previously failing seeds pass).
- **Uninstrumented Gradle test suite**: `./gradlew :resilience4j-ratelimiter:test` passed completely.

</details>

### `LMAX-Exchange/disruptor` (fork `uhvesta/disruptor`, 5 PRs)

#### #1 — Fix race in DisruptorTest#shouldTrackRemainingCapacity
- **Branch:** `fix/should-track-remaining-capacity-race` -> `master` | **State:** `open` | **Date:** 2026-12-10

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a data race and sequence-advancement race in `DisruptorTest#shouldTrackRemainingCapacity()` discovered and counterfactually proven with RewindJVM (`PROVEN_CAUSAL`, `|Δ|=1`, run `ace6cfc8`).

### Root Cause
1. `remainingCapacity[0]` was a non-volatile array element written by the consumer thread inside `EventHandler.onEvent(...)` and polled without synchronization on the test thread.
2. Even with visibility, `EventHandler.onEvent(...)` returns *before* `BatchEventProcessor.processEvents()` advances the consumer gating sequence (`sequence.set(endOfBatchSequence)` at `BatchEventProcessor.java:173`). If the test thread exited the polling loop before `sequence.set(endOfBatchSequence)` executed, `disruptor.getRingBuffer().remainingCapacity()` returned `3L` instead of `4L` (`AssertionError: Expected: is <4L> but: was <3L>`).

### Fix
- Use `AtomicLong` + `CountDownLatch` to synchronize reading the in-handler `remainingCapacity`.
- Call `disruptor.shutdown()` (which awaits `!hasBacklog()` after the gating sequence advances) before asserting full ring buffer capacity.

### Verification
- `rewind prove ace6cfc8` -> `PROVEN_CAUSAL` (`|Δ|=1`, `commonPrefixSteps=152`)
- `rewind prove --verify ./.rewind-rt/runs/ace6cfc8/proof.json` -> `FIXED`
- `rewind check --strategy pct --depth 5 --seeds 200 -- com.lmax.disruptor.dsl.DisruptorTest#shouldTrackRemainingCapacity` -> `200 passed, 0 failed`
- `rewind check --strategy all --spurious-wakeups --no-cache --seeds 200 -- com.lmax.disruptor.dsl.DisruptorTest#shouldTrackRemainingCapacity` -> `200 passed, 0 failed`
- `./gradlew --no-daemon --max-workers=2 cleanTest test checkstyleTest` -> `BUILD SUCCESSFUL`

</details>

#### #2 — Make JAR and archive build outputs reproducible and cache-relocatable
- **Branch:** `fix/reproducible-archives` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fixes non-reproducible and non-cache-relocatable archive outputs across `jar` and `assemble` builds, diagnosed and verified with Rewind (`verify-cache`, `audit-relocatability`, `check-build`).

## Root Cause

1. `AbstractArchiveTask` tasks (`jar`, `sourcesJar`, `javadocJar`, `jcstressJar`, `jcstressDistZip`, `jcstressDistTar`) preserved wall-clock file timestamps and filesystem entry ordering, causing archive bytes to differ on every build.
2. The `bnd(...)` configuration on `jar` emitted the `Bnd-LastModified` timestamp header in `META-INF/MANIFEST.MF`, and `jar.manifest` included `'Built-By': System.properties.get('user.name')`, leaking build timestamps and host user identity into `build/libs/disruptor-4.0.0-SNAPSHOT.jar`.

## Fix

- Configure `tasks.withType(AbstractArchiveTask).configureEach` with `preserveFileTimestamps = false` and `reproducibleFileOrder = true`.
- Add `'-reproducible': 'true'` and `'-noextraheaders': 'true'` to `jar`'s `bnd(...)` configuration to suppress `Bnd-LastModified` and normalize bnd-generated entry timestamps.
- Remove `'Built-By': System.properties.get('user.name')` from `jar.manifest.attributes`.

## Rewind & Gradle Verification

### Before
- `rewind verify-cache --dir . --json -- jar` -> exit `1`, `verdict: "not_reproducible"`, `relocatable: false` (`build/libs/disruptor-4.0.0-SNAPSHOT.jar`: entry `timestamp_changed` + `META-INF/MANIFEST.MF` `Bnd-LastModified` diff).
- `rewind verify-cache --dir . --json -- assemble` -> exit `1`, `verdict: "not_reproducible"`, `relocatable: false`, 6 non-reproducible outputs (`disruptor-4.0.0-SNAPSHOT.jar`, `disruptor-4.0.0-SNAPSHOT-sources.jar`, `disruptor-4.0.0-SNAPSHOT-javadoc.jar`, `disruptor-4.0.0-SNAPSHOT-jcstress.jar`, `disruptor-jcstress-4.0.0-SNAPSHOT.zip`, `disruptor-jcstress-4.0.0-SNAPSHOT.tar`).
- `rewind audit-relocatability --dir . --json -- jar` -> exit `1`, `verdict: "not_relocatable"`, `relocatable: false`.

### After
- `rewind verify-cache --dir . --json -- jar` -> exit `0`, `verdict: "relocatable"`, `84/84` outputs identical, `FROM-CACHE` observed.
- `rewind verify-cache --dir . --json -- assemble` -> exit `0`, `verdict: "relocatable"`, `783/783` outputs identical, `FROM-CACHE` observed.
- `rewind audit-relocatability --dir . --json -- jar` -> exit `0`, `verdict: "relocatable"`, `84/84` outputs identical.
- `rewind check-build --dir . --seeds 10 --output-file build/libs/disruptor-4.0.0-SNAPSHOT.jar --gradle-arg=--max-workers=2 --gradle-arg=--no-daemon --json -- jar` -> `10 passed, 0 failed`, `output_variants: 1` (`sha256:76f97077fbef2e59fa868acfccfa293c510e9722171068ff7f119c32a0e1f20d`).
- `./gradlew assemble check cleanTest test --max-workers=2 --no-daemon` -> `BUILD SUCCESSFUL`.

</details>

#### #3 — Fix Gradle Configuration Cache incompatibility in :jar (upgrade bnd plugin to 7.3.0)
- **Branch:** `fix/gradle-configuration-cache-bnd` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fixes Gradle Configuration Cache failure on `:jar` (and `assemble` / `build`), diagnosed and verified with Rewind (`verify-config-cache`).

## Root Cause

`biz.aQute.bnd.builder` `6.3.1` accesses `Task.project` at execution time inside `BundleTaskExtension$BuildAction`, which is unsupported under Gradle's Configuration Cache:

```
aQute.bnd.gradle.BundleTaskExtension$BuildAction.lambda$execute$1(BundleTaskExtension.java:365): invocation of 'Task.project' at execution time is unsupported.
```

## Fix

- Upgrade `biz.aQute.bnd.builder` plugin from `6.3.1` to `7.3.0` in `build.gradle`.
- Update the `jar` task configuration to use the `bundle { bnd(...) }` extension syntax introduced in bnd 7.x.

## Rewind & Gradle Verification

### Before
- `rewind verify-config-cache --dir . --gradle-arg=--max-workers=2 --gradle-arg=--no-daemon --json -- jar` -> `passed: false`, `incompatibleTasks: [":jar"]`, `kind: "task_project_access"`.
- `rewind verify-config-cache --dir . --rerun-tasks --gradle-arg=--max-workers=2 --gradle-arg=--no-daemon --json -- assemble` -> `passed: false`, `incompatibleTasks: [":jar"]`.

### After
- `rewind verify-config-cache --dir . --rerun-tasks --gradle-arg=--max-workers=2 --gradle-arg=--no-daemon --json -- jar` -> `passed: true`, `proofMode: "store_then_reuse"`, `0` problems.
- `rewind verify-config-cache --dir . --rerun-tasks --gradle-arg=--max-workers=2 --gradle-arg=--no-daemon --json -- assemble` -> `passed: true`, `proofMode: "store_then_reuse"`, `0` problems across all 11 tasks.
- `rewind verify-config-cache --dir . --rerun-tasks --gradle-arg=--max-workers=2 --gradle-arg=--no-daemon --json -- build` -> `passed: true`, `proofMode: "store_then_reuse"`, `0` problems across all 21 tasks.
- `./gradlew cleanTest test --max-workers=2 --no-daemon` -> `BUILD SUCCESSFUL`.

</details>

#### #4 — Fix lost-wakeup race in LiteTimeoutBlockingWaitStrategy
- **Branch:** `fix/lite-timeout-blocking-wait-strategy-lost-wakeup` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Root Cause

In `LiteTimeoutBlockingWaitStrategy#waitFor`, `signalNeeded.getAndSet(true)` was called **after** checking `cursorSequence.get() < sequence` with no subsequent re-check before calling `awaitNanos(mutex, nanos)`:

```java
while (cursorSequence.get() < sequence)
{
    signalNeeded.getAndSet(true);

    barrier.checkAlert();
    nanos = awaitNanos(mutex, nanos);
    if (nanos <= 0)
    {
        throw TimeoutException.INSTANCE;
    }
}
```

If a producer publishes the sequence and invokes `signalAllWhenBlocking()` between the `cursorSequence.get() < sequence` check and `signalNeeded.getAndSet(true)`, `signalNeeded.getAndSet(false)` observes `false` and skips `mutex.notifyAll()`. The consumer then sets `signalNeeded` to `true` and enters `awaitNanos(mutex, nanos)` despite the sequence already being available, blocking for the full timeout and spuriously throwing `TimeoutException.INSTANCE`.

(`LiteBlockingWaitStrategy` already guards against this exact race by re-checking `if (cursorSequence.get() >= sequence) { break; }` after `signalNeeded.getAndSet(true)`.)

Additionally, if `awaitNanos` returns `nanos <= 0` right as `cursorSequence` advances past `sequence`, checking `cursorSequence.get() < sequence` before throwing `TimeoutException.INSTANCE` avoids a spurious timeout when data is already available.

## Fix

- Re-check `cursorSequence.get() >= sequence` after `signalNeeded.getAndSet(true)` inside a `do { ... } while (cursorSequence.get() < sequence)` loop (matching `LiteBlockingWaitStrategy`).
- Only throw `TimeoutException.INSTANCE` when `nanos <= 0 && cursorSequence.get() < sequence`.
- Add concurrent regression test `LiteTimeoutBlockingWaitStrategyTest#shouldNotLoseSignalWhenSignalledConcurrently`.

## Verification

- **Before fix (Rewind deterministic schedule search)**: `3/100` failing schedules (`com.lmax.disruptor.TimeoutException`), `decidingStep = 26` (`T1` executes `signalNeeded.getAndSet(false)` at `LiteTimeoutBlockingWaitStrategy.java:67` after `T0` read `cursorSequence` and before `T0` set `signalNeeded` at `LiteTimeoutBlockingWaitStrategy.java:44`).
- **After fix (Rewind)**: `0/200` failures (`200/200` valid distinct schedules passed under `--strategy all --spurious-wakeups --seeds 200`, including replaying the 3 previously failing seeds).
- **Uninstrumented suite**: `./gradlew --no-daemon --max-workers=2 test checkstyleMain checkstyleTest` passed.

</details>

#### #5 — Reset BatchEventProcessor to IDLE after earlyExit on concurrent halt
- **Branch:** `fix/batch-event-processor-early-exit-idle` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Root Cause

When `BatchEventProcessor#halt()` is called concurrently with `run()` before `running.compareAndExchange(IDLE, RUNNING)` executes, `halt()` sets `running` to `HALTED` and `run()` takes the `earlyExit()` branch:

```java
private void earlyExit()
{
    notifyStart();
    notifyShutdown();
}
```

Unlike the normal `run()` path (`finally { notifyShutdown(); running.set(IDLE); }`), `earlyExit()` never resets `running` back to `IDLE`. As a result, after `run()` completes and `onShutdown()` has run:

1. `isRunning()` (`running.get() != IDLE`) remains `true` permanently even though the processor thread has exited.
2. Rerunning `run()` after `halt()` (which `BatchEventProcessor#run()` explicitly documents as supported: *"It is ok to have another thread rerun this method after a halt()"*) immediately takes `earlyExit()` again and never processes events.

## Fix

- In `BatchEventProcessor#earlyExit()`, wrap `notifyStart()` in `try`/`finally`, invoke `notifyShutdown()`, and reset `running` via `running.compareAndSet(HALTED, IDLE)`.
- Add concurrent regression test `BatchEventProcessorTest#shouldResetToIdleAndAllowRestartWhenHaltedConcurrentlyWithStart`.

## Verification

- **Before fix (Rewind deterministic schedule search)**: `12/30` failing schedules (`AssertionFailedError: expected: <false> but was: <true>`), `decidingStep = 4` (`T0` executes `running.set(HALTED)` at `BatchEventProcessor.java:79` before `T1` executes `running.compareAndExchange(IDLE, RUNNING)` at `BatchEventProcessor.java:112`; ordering predicate score `1.000`, `P(fail|order) = 1.00 vs 0.00`).
- **After fix (Rewind)**: `0/200` failures (`200/200` valid distinct schedules passed under `--strategy all --seeds 200`, including replaying all 12 previously failing seeds).
- **Uninstrumented suite**: `./gradlew --no-daemon --max-workers=2 test checkstyleMain checkstyleTest` passed.

</details>

### `reactor/reactor-pool` (fork `uhvesta/reactor-pool`, 5 PRs)

#### #1 — Fix GracefulShutdownInstrumentedPool timeout race, cold-Mono shutdown bypass, and cancelled-acquire hang
- **Branch:** `fix/rewind-graceful-shutdown-races` -> `main` | **State:** `open` | **Date:** 2026-12-11

<details>
<summary>Full PR description & root cause</summary>

## Summary

Three genuine production concurrency bugs discovered and formally verified in `GracefulShutdownInstrumentedPool` using Rewind (`rewind check --all-deterministic`, `--stale-reads`, `--detect-races`, and `rewind prove`):

1. **Data race & leaked timeout timer on non-volatile `Disposable timeout` (`disposeGracefully` vs `tryGracefulDone`)**
   - `Disposable timeout` was a plain non-volatile field written in `disposeGracefully()` and read/disposed in `tryGracefulDone()`. Under concurrent last-release and `disposeGracefully()`, `tryGracefulDone()` could read a stale placeholder or dispose the placeholder before `timeoutScheduler.schedule(...)` stored the real task, leaking the scheduled timer.
   - **Causal proof**: `rewind prove` → `PROVEN_PERTURBATION_CAUSAL` (`staleReads`, necessity & sufficiency proven) → after fix, `rewind prove --verify` → `FIXED` (`200/200` valid runs, replaying all 14 previously failing seeds first).
   - **Fix**: Replaced plain `Disposable timeout` with `final Disposable.Swap timeout = Disposables.swap()` using `timeout.update(...)` and `gracefulNotifier.tryEmitEmpty()`.
2. **Check-then-act / cold-`Mono` bypass of `isGracefulShutdown` in `trackAcquire()`**
   - `trackAcquire()` only checked `isGracefulShutdown.get() > 0` at assembly time, not inside `Mono.defer` after `acquireTracker.incrementAndGet()`, allowing cold `Mono`s created before `disposeGracefully()` (or racing with it) to bypass shutdown rejection.
   - **Causal proof**: `rewind prove` → `PROVEN_DETERMINISTIC` → `rewind prove --verify` → `FIXED` (`200/200` valid runs).
   - **Fix**: Added Dekker-ordered re-check inside `Mono.defer` after `acquireTracker.incrementAndGet()`.
3. **Lost graceful-shutdown completion when last pending acquire cancels or errors (`trackAcquire` `doFinally`)**
   - When a pending acquire cancelled or errored and `acquireTracker.decrementAndGet()` dropped to `0`, `tryGracefulDone()` was never invoked, causing `disposeGracefully(Duration)` to hang until timeout.
   - **Fix**: Invoke `tryGracefulDone().subscribe(...)` when `acquireTracker.decrementAndGet() == 0` in `doFinally`.

## Verification
- `rewind prove --verify`: `FIXED` on both proven bugs
- `rewind check --seeds 200`: `200/200` passed on all three regression tests
- Uninstrumented Gradle test suite: `./gradlew :reactor-pool:test --tests reactor.pool.decorators.GracefulShutdownInstrumentedPoolTest` → **BUILD SUCCESSFUL** (`33/33` passed, 5 new regression tests)

</details>

#### #2 — Fix SimpleDequePool concurrent disposal races in acquire, eviction, and release
- **Branch:** `fix/simple-deque-pool-dispose-races` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Three genuine production concurrency bugs discovered and verified in `SimpleDequePool` using Rewind:

1. **`acquire()` hang and `pendingSize` leak on concurrent `pendingOffer()` vs `disposeLater()`**
   - In `SimpleDequePool.pendingOffer()`, if `disposeLater()` swapped `PENDING` to `TERMINATED` after `doAcquire()` checked `isDisposed()`, `pendingOffer()` either returned silently (`pendingQueue == TERMINATED`) without failing the `Borrower`, or offered into the already-drained queue without re-checking `this.pending == TERMINATED`, causing `acquire()` to hang indefinitely.
   - **Rewind baseline**: `1/100` failure (`run 2189b83ff56b5a24`, `--strategy random`) — `rewind where` / `rewind events` confirmed `SimpleDequePool.java:585` returning silently without failing `Borrower` followed by `drainLoop()` returning at `SimpleDequePool.java:330`.
   - **Fix**: Fail the `Borrower` with `PoolShutdownException` when `pendingQueue == TERMINATED`, re-check `this.pending == TERMINATED` after `offerLast()`, guard `cancelAcquire()` against `TERMINATED`, and report `0` from `pendingAcquireSize()` once `PENDING` is `TERMINATED`.

2. **Data race on non-volatile `evictionTask` and post-disposal eviction re-scheduling (`evictInBackground` vs `disposeLater`)**
   - `evictionTask` was a plain non-volatile field written by `scheduleEviction()` and read/disposed by `disposeLater()`, and `evictInBackground()` unconditionally called `scheduleEviction()` even if `disposeLater()` ran concurrently, leaving a newly scheduled eviction task undisposed on `evictInBackgroundScheduler()`.
   - **Rewind baseline**: `45/50` failures (`run 5924d0b40414a36b`) and `17/20` failures (`run 558e516c23db6b51`), plus `diag.data_race` on `SimpleDequePool#evictionTask`.
   - **Fix**: Replaced plain `evictionTask` with `final Disposable.Swap evictionTask = Disposables.swap()` and guarded `scheduleEviction()` with `!isDisposed()` + `evictionTask.update(next)` so any task scheduled concurrently with `disposeLater()` is immediately disposed.

3. **Negative `acquiredSize()` from `QueuePooledRef.release()` decrementing `ACQUIRED` before `markDestroy()`**
   - On a disposed pool (or when `releaseHandler.apply()` throws), `QueuePooledRef.release()` executed `ACQUIRED.decrementAndGet(pool)` unconditionally before `if (markDestroy())`, so concurrent `release()` calls or `invalidate()` + `release()` decremented `ACQUIRED` twice.
   - **Rewind baseline**: `50/50` failures (`run 31319973007fdb39`, `acquiredSize()` became `-1`).
   - **Fix**: Moved `ACQUIRED.decrementAndGet(pool)` inside `if (markDestroy())` in both paths.

## Verification
- `rewind check --strategy random --no-cache --seeds 300` on `concurrentAcquireAndDisposeLaterTerminatesAndLeavesZeroPending`: **300/300 passed** (including re-running failing seed 74).
- `rewind check --strategy all --detect-races --no-cache --seeds 200` on `SimpleDequePoolDisposeRaceTest`: **200/200 passed** (including re-running all 50 previously failing seeds).
- Uninstrumented Gradle test suite & Spotless: `./gradlew :reactor-pool:test --tests reactor.pool.SimpleDequePoolDisposeRaceTest --tests reactor.pool.AcquireDefaultPoolTest :reactor-pool-micrometer:test spotlessCheck --max-workers=2 --no-daemon` → **BUILD SUCCESSFUL**.

</details>

#### #3 — Fix SamplingAllocationStrategy concurrent sample and counter races
- **Branch:** `fix/sampling-allocation-strategy-races` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Three genuine concurrency bugs discovered and verified in `SamplingAllocationStrategy` using Rewind:

1. **Lost updates on `countGetting` and `countReturning`**
   - `countGetting++` and `countReturning++` were non-atomic increments on plain `long` fields, losing updates and corrupting sample indices / modulo-100 sampling decisions under concurrent `getPermits()` / `returnPermits()`.
   - **Rewind baseline**: `6/50` failures on `concurrentGetAndReturnPermitsCountAndSample` (`run c9a95fa984589f96`: `expected: 20L but was: 10L`).
   - **Fix**: Made `countGetting` and `countReturning` `volatile long` updated atomically via `AtomicLongFieldUpdater` (`COUNT_GETTING`, `COUNT_RETURNING`).

2. **Wrong synchronization monitor in `sampleReturning()`**
   - `sampleReturning()` synchronized on `gettingSamples` while mutating `returningSamples`, leaving `returningSamples` unprotected against concurrent readers/iterators and causing unnecessary lock contention with `sampleGetting()`.
   - **Fix**: Synchronized `sampleReturning()` on `returningSamples`.

3. **`ConcurrentModificationException` in `returnPermits()` error path**
   - When `delegate.returnPermits()` failed concurrently with `getPermits()` calls, `Exceptions.multiple(gettingSamples)` and `gettingSamples.size()` / `returningSamples.size()` iterated/read the `LinkedList`s without synchronization.
   - **Rewind baseline**: `1/50` failure on `concurrentGetPermitsAndFailingReturnPermitsThrowsIllegalArgumentNotCme` (`run 99ebef4b17074285`: `ConcurrentModificationException` at `LinkedList.checkForComodification` via `Exceptions.multiple(Exceptions.java:171)`).
   - **Fix**: Snapshot `gettingSamples` under `synchronized (gettingSamples)`, read `returningSamples.size()` under `synchronized (returningSamples)`, and read `COUNT_GETTING` / `COUNT_RETURNING` atomically.

## Verification
- `rewind check --strategy all --detect-races --no-cache --seeds 200` on `SamplingAllocationStrategyTest`: **200/200 passed** (95% CI: failure rate < 1.5%).
- Uninstrumented Gradle tests, `japicmp`, and `spotlessCheck`: `./gradlew :reactor-pool:test --rerun-tasks --tests reactor.pool.introspection.SamplingAllocationStrategyTest --max-workers=2 --no-daemon` and `./gradlew :reactor-pool:japicmp spotlessCheck --max-workers=2 --no-daemon` → **BUILD SUCCESSFUL**.

</details>

#### #4 — Fix SimpleDequePool.drainLoop() resource, permit, and acquiredSize races on concurrent disposal
- **Branch:** `fix/simple-deque-pool-drainloop-dispose-races` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fixes three concurrent disposal races in `SimpleDequePool.drainLoop()` discovered and verified using Rewind:

1. **Orphaned idle resource & permit leak when `borrower == null || borrower.get()` during concurrent `disposeLater()` (`SimpleDequePool.java:363-374`)**
   - After polling an idle `slot` from `resources` (`idleResources`), if `disposeLater()` concurrently drained `pending` and swapped `IDLE_RESOURCES` to `null`, `drainLoop()` re-offered `slot` back into the already-detached `resources` deque and incremented `idleSize`, then returned on the next loop iteration without destroying `slot` or returning its permit (`idleSize == 1`, `allocatedSize == 1`, `destroyHandler` never called).
   - **Rewind baseline**: `15/30` failures on `drainLoopIdleSlotDisposeMustNotDecrementAcquiredBelowZero` (e.g. seed 0, run `9842f05e4aa3db50`).
   - **Fix**: Check `isDisposed()` before re-offering `slot`, and re-check `isDisposed() && addedIdle && resources.remove(slot) && slot.markDestroy()` after re-offering (matching `maybeRecycleAndDrain()`), destroying `slot` cleanly.

2. **Negative `acquiredSize()` (`-1`) when `disposeLater()` races with idle slot handoff (`SimpleDequePool.java:375-379`)**
   - When `isDisposed()` became true after `pendingPoll(borrowers)` succeeded and before `ACQUIRED.incrementAndGet(this)` (line 381), `drainLoop()` called `slot.invalidate().subscribe()`, which calls `ACQUIRED.decrementAndGet(pool)` (`SimpleDequePool.java:679`) for a slot that was never acquired, driving `acquiredSize()` to `-1`.
   - **Rewind baseline**: `acquiredSize() == -1` reproduced on seed 24 (`run 2319c8db10b22ab0`), `rewind events` confirming `SimpleDequePool.java:376 -> 679`.
   - **Fix**: Call `if (slot.markDestroy()) { destroyPoolable(slot).subscribe(); }` instead of `slot.invalidate().subscribe()`.

3. **Permanent permit leak (`allocatedSize() > 0`) when `disposeLater()` races after `getPermits(1)` (`SimpleDequePool.java:423-426`)**
   - After `allocationStrategy().getPermits(1)` granted permits and `pendingPoll(borrowers)` returned a borrower, if `isDisposed()` was true, `drainLoop()` failed the borrower and returned without calling `poolConfig.allocationStrategy().returnPermits(permits)`.
   - **Rewind baseline**: `4/30` failures on `drainLoopAllocationDisposeMustReturnPermits` (seed 0, run `33556146e6b756d2`), `rewind events` confirming `SimpleDequePool.java:423-425` returning without returning the permit.
   - **Fix**: Return `permits` via `poolConfig.allocationStrategy().returnPermits(permits)` before failing the borrower and returning.

## Verification

- **Rewind proof (`--seeds 200`, Wave E)**:
  - `SimpleDequePoolDrainDisposeRaceTest#drainLoopIdleSlotDisposeMustNotDecrementAcquiredBelowZero`: `15/30` failed pre-fix (16/16 previously failing schedules re-verified passed) -> **`200/200` passed (`valid=200`, `0` failed, 95% CI < 1.5%)**.
  - `SimpleDequePoolDrainDisposeRaceTest#drainLoopAllocationDisposeMustReturnPermits`: `4/30` failed pre-fix (4/4 previously failing schedules re-verified passed) -> **`200/200` passed (`valid=200`, `0` failed, 95% CI < 1.5%)**.
- **Uninstrumented Gradle suite**: `./gradlew :reactor-pool:test spotlessCheck --no-daemon --max-workers=2` — **BUILD SUCCESSFUL**.

</details>

#### #5 — Fix SimpleDequePool.warmup() and elementOffer() resource & permit leak on concurrent disposal
- **Branch:** `fix/simple-deque-pool-warmup-dispose-leak` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fixes two concurrent disposal resource/permit leaks in `SimpleDequePool.warmup()` and `SimpleDequePool.elementOffer()` discovered and verified using Rewind:

1. **`warmup()` ignores `elementOffer(p) == false` and allocates after disposal (`SimpleDequePool.java:229-268`)**
   - `warmup()` neither checked `isDisposed()` before claiming permits via `allocationStrategy().getPermits(0)` nor checked the `boolean` return value of `elementOffer(p)` inside `doOnNext`.
   - When `disposeLater()` ran before or during `warmup()`, `elementOffer(p)` returned `false` and `warmup()` dropped the allocated resource without calling `destroyPoolable()` or returning its permit — permanently leaking both the resource and `allocatedSize()`.
   - **Rewind baseline**: `30/30` failing schedules on `SimpleDequePoolWarmupDisposeRaceTest#warmupConcurrentWithDisposeMustDestroyResourcesAndReturnPermits` (`allocatedSize == 2`, `destroyed == 0`, seed 0 run `cd36e521f1aa0870`). `rewind where cd36e521f1aa0870 --step 143` + `rewind events` confirmed `T1` completed `disposeLater()` while `T0` executed `SimpleDequePool.java:245` callbacks and leaked both permits.
   - **Fix**: Short-circuit `warmup()` with `Mono.just(0)` if `isDisposed()` before `getPermits(0)`, and use `flatMap` so that whenever `elementOffer(p)` returns `false`, a temporary `QueuePooledRef` is marked destroyed and passed to `destroyPoolable(tempRef)` (returning the permit and invoking `destroyHandler`, matching `warmupMono()`).

2. **`elementOffer()` orphans idle slots in detached `IDLE_RESOURCES` deque on concurrent `disposeLater()` (`SimpleDequePool.java:521-532`)**
   - If `disposeLater()` swapped `IDLE_RESOURCES` to `null` and drained the deque after `elementOffer()` read a non-null `irq` reference and before `irq.offer(slot)`, `elementOffer()` enqueued `slot` into the already-detached deque, incremented `idleSize`, and returned `true`, permanently leaking the slot and permit.
   - **Fix**: Re-check `isDisposed() && irq.remove(slot)` after `irq.offer(slot)` (matching `maybeRecycleAndDrain()`), decrementing `idleSize` and returning `false` so the caller destroys the resource and returns the permit.

## Verification

- **Rewind proof (`--seeds 200`, Wave E)**:
  - `SimpleDequePoolWarmupDisposeRaceTest#warmupConcurrentWithDisposeMustDestroyResourcesAndReturnPermits`: `30/30` failed pre-fix -> `30/30` previously failing schedules passed -> **`200/200` passed (`valid=200`, `0` failed, 95% CI < 1.5%)**.
- **Uninstrumented Gradle suite**: `./gradlew :reactor-pool:test spotlessCheck --no-daemon --max-workers=2` — **BUILD SUCCESSFUL**.

</details>

### `junit-pioneer/junit-pioneer` (fork `uhvesta/junit-pioneer`, 4 PRs)

#### #1 — Fix midnight date-rollover flake in DisabledUntilExtensionTests
- **Branch:** `fix/disabled-until-midnight-rollover` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Fixes a midnight date-rollover flake in `DisabledUntilExtensionTests.shouldEnableTestWithUntilDateInThePast()`.
- Previously, `PioneerTestKit.executeTestMethod(...)` invoked `DisabledUntilExtension` (which calls `LocalDate.now()`), and the test subsequently called `LocalDate.now()` independently when asserting the report entry. If the date rolls over (or wall-clock adjustments cross midnight) between those calls, the assertion fails with mismatched dates.
- Captures `LocalDate before = LocalDate.now()` before `executeTestMethod` and `LocalDate after = LocalDate.now()` after, and asserts the report entry contains `"1993-01-01"` along with `before`, `after`, or `before +/- 1 day` (covering monotonic midnight rollover as well as non-monotonic wall-clock steps across midnight).

## Rewind & Test Verification
- **Before fix** (`rewind check --runtime jvm --junit --seeds 20 --unmanaged ignore --clock-epoch midnight --clock-chaos -- org.junitpioneer.jupiter.DisabledUntilExtensionTests#shouldEnableTestWithUntilDateInThePast`):
  - Failure rate: **7 / 20 (35%)** (`validRuns: 20`, `passed: 13`, `failed: 7`, e.g., `seed: 0`, `runId: 2a0a20500ee1570f`)
  - `decidingStep`: `None` (deterministic wall-clock date rollover mismatch: expected `2026-06-16`, actual execution date `2026-06-15`)
  - `eventHash`: `sha256:67c03e190bc02abff8efd4624502c49dfc7996cc3ce3ff61cee5d49a4e30986e`
- **After fix**:
  - `rewind check --runtime jvm --junit --seeds 200 --jobs 2 --no-cache --unmanaged ignore --clock-epoch midnight --clock-chaos -- org.junitpioneer.jupiter.DisabledUntilExtensionTests#shouldEnableTestWithUntilDateInThePast`: **0 / 200 failures** (`validRuns: 200`, `passed: 200`, `failed: 0`, `harnessErrors: 0`)
- **Uninstrumented checks & tests**:
  - `./gradlew checkstyleTest spotlessCheck test --tests org.junitpioneer.jupiter.DisabledUntilExtensionTests --no-daemon --max-workers=2`: **BUILD SUCCESSFUL** (`7/7` tests passed, Checkstyle & Spotless clean)

</details>

#### #2 — Use monotonic System.nanoTime() and Locale.ROOT in StopwatchExtension
- **Branch:** `fix/stopwatch-monotonic-clock` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

- Replaces non-monotonic wall-clock timing (`Clock.systemUTC()` / `clock.instant().toEpochMilli()`) in `StopwatchExtension` with `System.nanoTime()` converted via `TimeUnit.NANOSECONDS.toMillis(Math.max(0L, System.nanoTime() - launchTime))`.
- Passes `Locale.ROOT` to `String.format(...)` when formatting the elapsed-time report entry (`Execution of '%s' took [%d] ms.`).

## Root Cause

1. **Wall-clock skew / negative durations**: `StopwatchExtension` previously measured elapsed test execution time using `Clock.systemUTC()`. Any backwards wall-clock adjustment (NTP step, VM clock drift, or clock perturbation) between `beforeTestExecution` and `afterTestExecution` caused `calculateElapsedTime` to return negative durations (e.g., `[-4288] ms.`), failing `StopwatchExtensionTests` regex assertions (`\[[0-9]*\] ms.`) and producing invalid elapsed times for `@Issue` integration.
2. **Locale-dependent integer formatting**: `String.format("Execution of '%s' took [%d] ms.", ...)` used the JVM default locale, producing non-ASCII digits (e.g., `[٠] ms.`) under locales with non-Latin numbering systems.

## Rewind & Test Verification

### Before fix
- `rewind check --runtime jvm --junit --unmanaged ignore --clock-chaos --seeds 20 --jobs 2 -- org.junitpioneer.jupiter.StopwatchExtensionTests`:
  - **13 / 20 failures** (e.g., `seed 3`, `runId ea151d529f67ad92`): `Execution of 'stopwatchExtensionShouldBeExecutedWithAnnotationOnClassAndMethodLevel()' took [-4288] ms.`
- `rewind check --runtime jvm --junit --unmanaged ignore --locale-chaos --seeds 15 --jobs 2 -- org.junitpioneer.jupiter.StopwatchExtensionTests`:
  - **1 / 15 failure** (`seed 12`, `runId b6f6bdeae21854ba`): `Execution of 'stopwatchExtensionShouldBeExecutedWithAnnotationOnClassAndMethodLevel()' took [٠] ms.`

### After fix
- `rewind check --runtime jvm --junit --unmanaged ignore --clock-chaos --locale-chaos --seeds 200 --jobs 2 -- org.junitpioneer.jupiter.StopwatchExtensionTests`:
  - **0 / 200 failures** (`validRuns: 200`, `passed: 200`, `failed: 0`, including all 13 previously failing seeds re-verified).
- `./gradlew spotlessApply spotlessCheck checkstyleMain checkstyleTest test --tests org.junitpioneer.jupiter.StopwatchExtensionTests --tests org.junitpioneer.jupiter.issue.IssueExtensionIntegrationTests --max-workers=2`:
  - **BUILD SUCCESSFUL** (6/6 tests passed, Spotless and Checkstyle clean).

</details>

#### #3 — Use Locale.ROOT for case conversion in ReplaceCamelCaseAndUnderscoreAndNumber
- **Branch:** `fix/displayname-generator-locale` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

- Uses `Locale.ROOT` in `ReplaceCamelCaseAndUnderscoreAndNumber` for `.toUpperCase(Locale.ROOT)` and `.toLowerCase(Locale.ROOT)`.
- Adds a regression test case `isValueNegative()` in `ReplaceCamelCaseAndUnderscoreAndNumberTests` to cover leading lowercase `i` capitalization as well.

## Root Cause

`ReplaceCamelCaseAndUnderscoreAndNumber` previously called `String.toUpperCase()` and `String.toLowerCase()` without a `Locale`. Under Turkic default locales (`tr-TR`, `az-AZ`), `"I".toLowerCase()` produces dotless `'ı'` (`\u0131`) and `"i".toUpperCase()` produces dotted `'İ'` (`\u0130`), corrupting generated JUnit display names (e.g., `"Should return error when maxResults ıs negative"`, `"Should return the number of errors as numberOfErrors ınferior or equal to 15"`).

## Rewind & Test Verification

### Before fix
- `rewind check --runtime jvm --junit --unmanaged ignore --collection-shuffle --tz-chaos --locale-chaos --clock-chaos --seeds 10 --jobs 2 -- org.junitpioneer.jupiter.displaynamegenerator.ReplaceCamelCaseAndUnderscoreAndNumberTests`:
  - **2 / 10 failures** (`seeds: 8, 9`, `runId ce420ba2ae3533cc`):
    - Actual: `"TEST: Should return error when maxResults ıs negative"`, `"TEST: Should return the number of errors as numberOfErrors ınferior or equal to 5 (String)"`, `"TEST: Should return the number of errors as numberOfErrors ınferior or equal to 15"`

### After fix
- `rewind check --runtime jvm --junit --unmanaged ignore --collection-shuffle --tz-chaos --locale-chaos --seeds 200 --jobs 2 -- org.junitpioneer.jupiter.displaynamegenerator.ReplaceCamelCaseAndUnderscoreAndNumberTests`:
  - **0 / 200 failures** (`validRuns: 200`, `passed: 200`, `failed: 0`, including previously failing seeds 8 and 9).
- `./gradlew spotlessApply spotlessCheck checkstyleMain checkstyleTest test --tests org.junitpioneer.jupiter.displaynamegenerator.ReplaceCamelCaseAndUnderscoreAndNumberTests --max-workers=2`:
  - **BUILD SUCCESSFUL** (Spotless and Checkstyle clean, test passed).

</details>

#### #4 — Use Locale.ROOT for integer formatting in extensions and argument providers
- **Branch:** `fix/locale-independent-numeric-formatting` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

- Passes `Locale.ROOT` to `String.format(...)` when formatting `%d` integer counts/durations in JUnit Pioneer extensions and argument providers:
  - `RangeSourceArgumentsProvider`
  - `CartesianFactoryArgumentsProvider`
  - `ResourceExtension`
  - `SimpleAggregator`
  - `DisableIfNotReachableExtension`
  - `RetryingTestExtension`
  - `TimeoutExtension`
- Updates `SimpleAggregatorTests` and `TestIntegrationTests` assertions to match locale-independent ASCII numeric formatting.

## Root Cause

`String.format(..., %d)` without an explicit `Locale` uses the JVM's default `Locale.Category.FORMAT` locale. Under locales with non-ASCII numbering systems (e.g., Arabic-Indic numerals via `--locale-chaos`), `%d` formats integers as localized digits (`١`, `٢`) instead of ASCII digits (`1`, `2`), breaking exception messages and failing tests that match ASCII numbers.

## Rewind & Test Verification

### Before fix (`--locale-chaos --seeds 15`)
- `org.junitpioneer.jupiter.params.RangeSourceArgumentsProviderTests`: **2 / 15 failures** (`seeds: 2, 12`, `runId 0c4019c71c09b448`):
  - `"Expected exactly one annotation to provide an ArgumentSource, found ٢."` (expected `2.`)
- `org.junitpioneer.jupiter.cartesian.CartesianTestFactoryTests`: **2 / 15 failures** (`seeds: 2, 12`, `runId 7de96555866b88b7`):
  - `"Expected [١] parameter sets, but got [٢]."` (expected `[0-9]`)
- `org.junitpioneer.jupiter.resource.ResourcesTests$WhenTestMethodHasTwoParamsAnnotatedWithSharedAnnotationWithSameFactoryAndNameTests`: **2 / 15 failures** (`seeds: 2, 12`, `runId f82143ab511715b8`):
  - `"A test method has ٢ parameters annotated with @Shared..."` (expected `2`)

### After fix
- `rewind check --runtime jvm --junit --unmanaged ignore --locale-chaos --seeds 200 --jobs 2 -- org.junitpioneer.jupiter.params.RangeSourceArgumentsProviderTests`: **0 / 200 failures** (`validRuns: 200`, `passed: 200`)
- `rewind check --runtime jvm --junit --unmanaged ignore --locale-chaos --seeds 200 --jobs 2 -- org.junitpioneer.jupiter.cartesian.CartesianTestFactoryTests`: **0 / 200 failures** (`validRuns: 200`, `passed: 200`)
- `rewind check --runtime jvm --junit --unmanaged ignore --locale-chaos --seeds 200 --jobs 2 -- 'org.junitpioneer.jupiter.resource.ResourcesTests$WhenTestMethodHasTwoParamsAnnotatedWithSharedAnnotationWithSameFactoryAndNameTests'`: **0 / 200 failures** (`validRuns: 200`, `passed: 200`)
- `rewind check --runtime jvm --junit --unmanaged ignore --locale-chaos --seeds 20 --jobs 2 -- org.junitpioneer.jupiter.params.SimpleAggregatorTests`: **0 / 20 failures**
- `rewind check --runtime jvm --junit --unmanaged ignore --locale-chaos --seeds 20 --jobs 2 -- org.junitpioneer.vintage.TestIntegrationTests`: **0 / 20 failures**
- `./gradlew check --max-workers=2`: **BUILD SUCCESSFUL** (full test suite, `demoTests`, `javadoc`, `checkstyle*`, `spotlessCheck` all green).

</details>

### `lysine-dev/okio` (fork `uhvesta/okio`, 4 PRs)

#### #1 — Fix PipeTest thread leaks, PipeKotlinTest spurious wakeups, and SocketTest port leaks
- **Branch:** `fix/rewind-pipe-timeout-and-socket-leaks` -> `main` | **State:** `open` | **Date:** 2026-12-10

<details>
<summary>Full PR description & root cause</summary>

## Summary

Three deterministic concurrency, synchronization, and resource-leak bugs found and verified in Okio's JVM test suite using Rewind (`rewind check --all-deterministic`, `--spurious-wakeups`, `--detect-port-leaks`, and `rewind prove`):

1. **`TestExecutor` / `PipeTest` worker thread leaks & unawaited futures**
   - `TestExecutor.intercept()` only called `executorService.shutdown()` without `awaitTermination()` or joining worker threads, and `PipeTest` left background reader/writer futures unawaited.
   - **Causal proof**: `rewind prove` → `PROVEN_PERTURBATION_CAUSAL` → after fix, `rewind prove --verify` → `FIXED` (`200/200` seeds passed).
2. **`PipeKotlinTest` spurious & lost wakeups in `TimeoutWritingSink`, `TimeoutFlushingSink`, `TimeoutClosingSink`**
   - Each sink called `(this as Object).wait()` without a `while (!timedOut)` predicate guard, allowing spurious wakeups or lost `notifyAll()` signals if `timedOut()` fired before `wait()`.
   - **Verification**: `rewind check --spurious-wakeups --seeds 200` passed `200/200` on all three sinks.
3. **`SocketTest` / `SocketTimeoutTest` unclosed `ServerSocket` leaks & unjoined `createSocketPair` threads**
   - `createSocketPair`, `createSocketPairThatThrowsOnClose`, and `SocketTimeoutTest` never closed their ephemeral `ServerSocket`s or joined the accept thread.
   - **Verification**: `rewind check --detect-port-leaks --seeds 200` passed `200/200`.

## Verification
- `rewind prove --verify`: `FIXED`
- `rewind check --all-deterministic --seeds 200`: `200/200` passed
- Uninstrumented Gradle suite: `./gradlew :okio:jvmTest :okio:spotlessCheck :okio-testing-support:spotlessCheck --rerun-tasks` passed

</details>

#### #2 — Eliminate Watchdog Thread.sleep races in AsyncTimeoutTest
- **Branch:** `fix/async-timeout-test-watchdog-sync` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Replace `Thread.sleep(...)` synchronization against the background `Okio Watchdog` thread in `AsyncTimeoutTest` with deterministic callback awaiting (`awaitTimedOut` / `CountDownLatch`).

## Root Cause
`AsyncTimeoutTest` tests that verify a timeout fired previously slept for a fixed margin (250ms–1250ms) before calling `exit()`, `cancel()`, or `assertTimedOut(...)`. Under OS scheduler starvation or slow CI execution, the test thread can wake up before the `Okio Watchdog` thread acquires `AsyncTimeout.lock`, transitions `state` to `STATE_TIMED_OUT`, and invokes `timedOut()`, causing `exit()` to return `false` (`AssertionFailedError: expected: <true> but was: <false>`) or wrapped `Sink`/`Source` tests to miss `InterruptedIOException` (`IOException: exception and timeout`).

Rewind's `sleep-sweep` (`starve` and `0x` probes) directly reproduced this race across `singleInstanceTimedOut` (`AsyncTimeoutTest.kt:66`), `instancesAddedAtEnd` (`AsyncTimeoutTest.kt:86`), `instancesAddedAtFront` (`AsyncTimeoutTest.kt:100`), `deadlineOnly` (`AsyncTimeoutTest.kt:168`), `deadlineStartsBeforeEnter` (`AsyncTimeoutTest.kt:201`), `wrappedSinkTimesOut` (`AsyncTimeoutTest.kt:220`), `wrappedSourceTimesOut` (`AsyncTimeoutTest.kt:272`), `wrappedThrowsWithTimeout` (`AsyncTimeoutTest.kt:307`), `enterSleepCancelExit` (`AsyncTimeoutTest.kt:407`), `enterSleepCancelCancelExit` (`AsyncTimeoutTest.kt:420`), `cancelEnterSleepExit` (`AsyncTimeoutTest.kt:449`), and `enterCancelSleepExitEnterSleepExit` (`AsyncTimeoutTest.kt:484`).

## Fix
- Added `awaitTimedOut(vararg expected: Timeout)` using `timedOut.poll(10, TimeUnit.SECONDS)` to synchronize deterministically on `RecordingAsyncTimeout.timedOut()` (which runs after `AsyncTimeout.awaitTimeout()` sets `STATE_TIMED_OUT`), including before late `cancel()` calls in `enterSleepCancelExit` / `enterSleepCancelCancelExit`.
- Added `newLatchTimeout(latch)` for the `wrapped*TimesOut` and `wrappedThrowsWithTimeout` tests so the fake `Sink`/`Source` awaits `timedOut()` via `CountDownLatch.await(10, TimeUnit.SECONDS)` instead of `Thread.sleep(500)`.

## Verification
- **Before (`rewind sleep-sweep`)**: `starve` failed with `timing_margin` on `singleInstanceTimedOut` (`e9a3bc46fc6ad169`), `instancesAddedAtEnd` (`212fa4fc6042a76e`), `instancesAddedAtFront` (`c2c1b5178dc74237`), `deadlineOnly` (`f671641ba7ddd17b`), `deadlineStartsBeforeEnter` (`a9176ecaf7db1bda`), `wrappedSinkTimesOut` (`4b6d476fb4c87a01`), `wrappedThrowsWithTimeout` (`064f0a2a6a9cb0ff`), `enterSleepCancelExit` (`7a528558b287a466`), `enterSleepCancelCancelExit` (`09d555b2f92acb1a`), `cancelEnterSleepExit` (`e77163ec74b5ef63-2`), and `enterCancelSleepExitEnterSleepExit` (`47f2116436e3357f`).
- **After (`rewind sleep-sweep`)**: `flippingSites: []`, `starve` and `0x` passed across all 10 re-swept methods.
- **After (`rewind check --strategy all --seeds 200 --jobs 2 -- okio.AsyncTimeoutTest`)**: `200 schedules (200 distinct, jvm): 200 passed, 0 failed (95% CI: failure rate < 1.5%)` (`valid=200`).
- **Uninstrumented Gradle**: `./gradlew :okio:jvmTest --tests okio.AsyncTimeoutTest :okio:spotlessCheck --max-workers=2` passed (30 executed tests passed, 1 pre-existing `@Disabled` test skipped).

</details>

#### #3 — Fix TOCTOU race in NioFileSystemWrappingFileSystem.createDirectory
- **Branch:** `fix/nio-wrapping-filesystem-create-directory-toctou` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a production TOCTOU (time-of-check to time-of-use) race condition in `NioFileSystemWrappingFileSystem.createDirectory(dir, mustCreate)` when `mustCreate = false` and two threads concurrently create the same directory.

### Root Cause
`createDirectory(dir, mustCreate)` checked `val alreadyExist = metadataOrNull(dir)?.isDirectory == true` *before* calling `dir.resolve().createDirectory()`, then consulted that stale `alreadyExist` boolean inside `catch (e: IOException)`:
- Two threads both observe `alreadyExist = false`.
- Thread 1 succeeds in `dir.resolve().createDirectory()`.
- Thread 2 throws `FileAlreadyExistsException` (`IOException`), checks the stale `if (alreadyExist) return`, and erroneously throws `IOException("failed to create directory: $dir", e)` despite `mustCreate = false` and the directory existing.

Compare `JvmSystemFileSystem.createDirectory`, which checks `metadataOrNull(dir)?.isDirectory == true` *after* `mkdir()` fails.

### Reproduction & Verification (Rewind)
- **Pre-fix (`--strategy random --seeds 50`)**: **50/50 failed** (`java.io.IOException: failed to create directory: .../concurrent-dir` at `NioFileSystemWrappingFileSystem.kt:152`; passing schedule fork confirmed at `425ace3b36eb828b`).
- **Root cause verified via `rewind where f03c3390628357ae-2 --step 526`**: `T1` and `T2` both entered `NioFileSystemWrappingFileSystem.kt:143` before either created the directory, causing the losing thread to fail at `NioFileSystemWrappingFileSystem.kt:152`.
- **Fix**: Attempt `dir.resolve().createDirectory()` directly and check `metadataOrNull(dir)?.isDirectory == true` inside `catch (e: IOException)` (returning when `!mustCreate`, or throwing `IOException("$dir already exists.", e)` when `mustCreate`), matching `JvmSystemFileSystem.createDirectory`.
- **Post-fix (`--strategy random --seeds 200`)**: **200/200 passed** (`valid=200`, all 50 previously failing seeds pass).
- **Uninstrumented Gradle test suite**: `./gradlew :okio:jvmTest --tests NioJimFileSystemWrappingFileSystemTest --tests NioDefaultFileSystemWrappingFileSystemTest` passed completely.

</details>

#### #4 — Fix unsynchronized default argument reads in Throttler.bytesPerSecond
- **Branch:** `fix/throttler-bytes-per-second-default-arg-race` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a production concurrency bug in `Throttler.bytesPerSecond(...)` where Kotlin's default parameter expressions (`waitByteCount: Long = this.waitByteCount`, `maxByteCount: Long = this.maxByteCount`) are evaluated *outside* `lock.withLock`, causing torn reads (`IllegalArgumentException` from `require(maxByteCount >= waitByteCount)`) and lost updates under concurrent calls.

### Root Cause
In Kotlin bytecode (`bytesPerSecond$default`), default parameter expressions are evaluated before entering `bytesPerSecond(...)`, i.e., before acquiring `this.lock`. When Thread 1 calls `bytesPerSecond(rate1, waitByteCount = 10, maxByteCount = 50)` concurrently with Thread 2 calling `bytesPerSecond(rate2)` (using defaults):
1. **Torn read (`IllegalArgumentException`)**: Thread 2 reads old `this.waitByteCount` (`100`) before Thread 1 writes `10`, and new `this.maxByteCount` (`50`) after Thread 1 writes `50`, triggering `require(maxByteCount >= waitByteCount)` failure at `Throttler.kt:68`.
2. **Lost update**: Thread 2 reads old `this.waitByteCount` (`100`) and `this.maxByteCount` (`200`) before Thread 1 updates them, then acquires `lock` after Thread 1 and clobbers `waitByteCount` / `maxByteCount` back to stale `(100, 200)`.

### Reproduction & Verification (Rewind)
- **Pre-fix (`--strategy random --seeds 50`)**: **50/50 failed** across 2 distinct clusters:
  - 49/50 clobbered `maxByteCount` (`expected:<50L> but was:<200L>`, run `372a2d6dff8d9532`, `decidingRange = 24..=33`).
  - 1/50 torn read throwing `java.lang.IllegalArgumentException` at `Throttler.kt:68` (run `e8de4a6607fac353`).
- **Root cause verified via `rewind where 372a2d6dff8d9532 --step 24`**: `T2` performed unlocked `getfield okio/Throttler.waitByteCount` (step 22, `Throttler.kt:62`) and `getfield okio/Throttler.maxByteCount` (step 27, `Throttler.kt:63`) while `T1` held `lock:1`.
- **Fix**: Use `Long.MIN_VALUE` sentinel defaults on `waitByteCount` / `maxByteCount` and resolve omitted parameters from `this.waitByteCount` / `this.maxByteCount` strictly inside `lock.withLock`, preserving 100% JVM/Kotlin binary compatibility (`:okio:jvmApiCheck` passes).
- **Post-fix (`--strategy random --seeds 200`)**: **200/200 passed** (`valid=200`, all 50 previously failing seeds pass).
- **Uninstrumented Gradle test & ABI suite**: `./gradlew :okio:jvmApiCheck :okio:jvmTest --tests okio.ThrottlerTakeTest` passed completely.

</details>

### `lysine-dev/retrofit` (fork `uhvesta/retrofit`, 4 PRs)

#### #1 — Shut down MockRetrofit executor and join helper thread in BehaviorDelegateTest
- **Branch:** `fix/behavior-delegate-test-executor-leak` -> `trunk` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Save the `MockRetrofit` instance created in `@Before setUp()` and shut down its `backgroundExecutor()` (via `shutdownNow()` + `awaitTermination(5, SECONDS)`) in `@After tearDown()` so the default `Executors.newCachedThreadPool()` threads do not leak across test runs.
- Join the helper cancellation thread in `syncCanBeCanceled` in a `finally` block so it never outlives the test method.

## Verification
- Uninstrumented: `./gradlew :retrofit-mock:spotlessCheck :retrofit-mock:test --tests retrofit2.mock.BehaviorDelegateTest --no-daemon --max-workers=2 --rerun-tasks` (passed).
- Rewind deterministic check (`--gradle-task :retrofit-mock:test --all-deterministic --seeds 200 --jobs 2 --no-cache`): **200/200 passed**, 0 failed (`validRuns=200`).

</details>

#### #2 — Fix ClassCastException race in Retrofit.loadServiceMethod on concurrent parse failure
- **Branch:** `fix/load-service-method-race` -> `trunk` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a 3-thread race condition in `Retrofit.loadServiceMethod` (`retrofit/src/main/java/retrofit2/Retrofit.java`) that throws `ClassCastException: class java.lang.Object cannot be cast to class retrofit2.ServiceMethod` when concurrent annotation parsing fails.

## Root Cause
1. Thread 1 inserts `lock1 = new Object()` into `serviceMethodCache` and enters `ServiceMethod.parseAnnotations(...)` while holding `lock1`.
2. Thread 2 observes `lookup = lock1` and blocks on `synchronized (lock1)` (`Retrofit.java:255`).
3. Thread 1 fails parsing, removes `method` from `serviceMethodCache` (`Retrofit.java:239`), and releases `lock1`.
4. Before Thread 2 reads `serviceMethodCache.get(method)` at line 256, Thread 3 calls `loadServiceMethod`, inserts `lock3 = new Object()`, and begins parsing under `lock3`.
5. Thread 2 wakes up, reads `result = lock3` (`result != null`), bypasses `if (result == null) continue;`, and casts `lock3` to `(ServiceMethod<?>)` at line 261 -> `ClassCastException`.

## Fix
- Use two-argument `serviceMethodCache.remove(method, lock)` on parse failure.
- Check `if (!(result instanceof ServiceMethod<?>)) { continue; }` instead of `if (result == null)` after acquiring `lookup`.
- Added regression test `RetrofitTest.concurrentAnnotationParsingFailureRetriesWithoutClassCastException`.

## Verification (Rewind)
- **Before**: `rewind check --runtime jvm --junit --include-package retrofit2 --strategy all --seeds 30 --jobs 2 --max-steps 500000 -- retrofit2.RetrofitTest#concurrentAnnotationParsingFailureRetriesWithoutClassCastException` -> **19/30 failed** (first failure: `seed 0`, run `7313198a623a8889`, `ClassCastException` at `Retrofit.java:261`; `rewind where` confirmed `T4` holding `lock3` while `T3` read `lock3` after acquiring `lock1`).
- **After**: 200-seed Rewind proof with the exact same flags -> **200/200 passed, 0 failed** (95% CI failure rate < 1.5%).
- **Uninstrumented**: `./gradlew :retrofit:animalsnifferMain :retrofit:java-test:test :retrofit:kotlin-test:test :retrofit:spotlessCheck :retrofit:java-test:spotlessCheck` -> **BUILD SUCCESSFUL**.

</details>

#### #3 — Check disposed before delivering onFailure in RxJava2/3 CallEnqueueObservable
- **Branch:** `fix/rxjava-dispose-failure-race` -> `trunk` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a concurrency race in `CallEnqueueObservable.onFailure` for both `retrofit-adapters:rxjava2` and `retrofit-adapters:rxjava3` where `observer.onError(t)` could be delivered after `dispose()` had already been called.

## Root Cause
`CallEnqueueObservable.CallCallback.dispose()` sets `disposed = true` (line 97) and then invokes `call.cancel()` (line 98). While `onResponse` guards with `if (disposed) return;` (line 59), `onFailure` only checked `if (call.isCanceled()) return;` (line 85). If `onFailure` executes in the window after `disposed = true` and before `call.cancel()` marks the underlying `Call` canceled, `call.isCanceled()` is still `false` and `observer.onError(t)` is erroneously delivered to a disposed `Observer`.

## Fix
Guard `onFailure` with `if (disposed || call.isCanceled()) return;` in both `rxjava2` and `rxjava3` `CallEnqueueObservable.java`, and add `CancelDisposeTest.disposeBeforeCallCancelPreventsOnError` in both modules.

## Verification (Rewind)
- **Before**:
  - `rxjava2`: `rewind check --runtime jvm --junit --include-package retrofit2 --strategy pct --seeds 10 --jobs 2 -- retrofit2.adapter.rxjava2.CancelDisposeTest#disposeBeforeCallCancelPreventsOnError` -> **10/10 failed** (first failure: `seed 0`, run `7d6201150538c4d7`; `rewind where` confirmed `T0` set `disposed = true` at line 97 while `T2` entered `onFailure` at line 85 with `call.isCanceled() == false` and called `observer.onError(t)`).
  - `rxjava3`: **10/10 failed** (first failure: `seed 0`, run `93a1da51be985518`).
- **After**: 200-seed Rewind proofs on both `rxjava2` and `rxjava3` -> **200/200 passed, 0 failed** on each (95% CI failure rate < 1.5%).
- **Uninstrumented**: `./gradlew :retrofit-adapters:rxjava2:test :retrofit-adapters:rxjava3:test :retrofit-adapters:rxjava2:animalsnifferMain :retrofit-adapters:rxjava3:animalsnifferMain :retrofit-adapters:rxjava2:spotlessCheck :retrofit-adapters:rxjava3:spotlessCheck` -> **BUILD SUCCESSFUL**.

</details>

#### #4 — Fix BehaviorCall cancellation races and lost callbacks
- **Branch:** `fix/behavior-call-cancel-race` -> `trunk` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes multiple concurrency and cancellation races in `retrofit2.mock.BehaviorCall` (`retrofit-mock/src/main/java/retrofit2/mock/BehaviorCall.java`) where canceling a call could drop the `Callback` completely, deadlock `BehaviorCall.execute()`, miss interrupting `delaySleep()`, or leave the underlying `delegate` uncanceled.

## Root Cause
1. `enqueue` submitted work via `backgroundExecutor.submit(...)` and `cancel()` called `task.cancel(true)`. If `cancel()` ran after `submit()` and before the worker entered `FutureTask.run()`, `FutureTask` never invoked `Runnable.run()`, so `callback.onFailure(...)` was never delivered and `BehaviorCall.execute()` (`latch.await()` at line 152) hung indefinitely.
2. If `cancel()` raced after `submit()` started the worker (entering `Thread.sleep`) and before `this.task = ...` was stored, `cancel()` observed `task == null` and failed to interrupt `delaySleep()`.
3. `delaySleep()` did not re-check `canceled` on return, and `cancel()` never called `delegate.cancel()`.

## Fix
- Switch to `backgroundExecutor.execute(...)` so the cancellation path always executes and delivers `callback.onFailure`.
- Track `sleepingThread` under `cancelLock` around `Thread.sleep`, interrupting `sleepingThread` under `cancelLock` in `cancel()` and clearing `Thread.interrupted()` in `finally` under `cancelLock` so pooled threads never leak stray interrupts.
- Re-check `!canceled` on `delaySleep()` return, guard callback delivery with an `AtomicBoolean`, and invoke `delegate.cancel()` in `cancel()`.
- Added `BehaviorCallTest` covering `executeAndCancelConcurrentlyDoesNotHang`, `enqueueAndCancelConcurrentlyAlwaysDeliversFailure`, and `cancelCancelsDelegateCall`.

## Verification (Rewind)
- **Before**: `rewind check --runtime jvm --junit --include-package retrofit2 --strategy all --seeds 30 --jobs 2 -- retrofit2.mock.BehaviorCallTest` -> **30/30 failed** across all 3 failure modes (`execute()` hung at `BehaviorCall.java:152` `cond.await`, `enqueue()` dropped failure callback, and `delegate.cancel()` never called).
- **After**: `rewind check --runtime jvm --junit --include-package retrofit2 --strategy all --seeds 200 --jobs 2 -- retrofit2.mock.BehaviorCallTest` -> **200/200 passed, 0 failed** (`confidence=high`, `threads=(managed=4 adopted=0 unmanaged=0)`, 95% CI failure rate < 1.5%).
- **Uninstrumented**: `./gradlew :retrofit-mock:jar :retrofit-mock:testClasses :retrofit-mock:animalsnifferMain :retrofit-mock:spotlessCheck :retrofit-mock:test` -> **BUILD SUCCESSFUL**.

</details>

### `micrometer-metrics/context-propagation` (fork `uhvesta/context-propagation`, 2 PRs)

#### #1 — Fix DefaultContextSnapshot AIOOBE race, ContextRegistry registration races, and ContextWrappingTests timing/thread leaks
- **Branch:** `fix/rewind-registry-and-snapshot-concurrency` -> `main` | **State:** `open` | **Date:** 2026-12-11

<details>
<summary>Full PR description & root cause</summary>

## Summary

Four formally proven production concurrency bugs plus executor-jitter timing flakes & thread leaks discovered and verified in `micrometer-metrics/context-propagation` using Rewind (`rewind check --all-deterministic`, `--strategy exhaustive`, `--queue-delay-max-ms 50`, and `rewind prove`):

1. **`DefaultContextSnapshot.setThreadLocals()` & `DefaultScope.close()` `ArrayIndexOutOfBoundsException` on concurrent `CopyOnWriteArrayList` mutation**
   - Indexed `size()` + `get(i)` loops over `contextRegistry.getThreadLocalAccessors()` threw `ArrayIndexOutOfBoundsException` when an accessor was concurrently removed (leaving `Scope.close()` half-restored and leaking ThreadLocals).
   - **Causal proof**: `rewind prove` → `PROVEN_CAUSAL` (`single_schedule_switch`, `|Δ|=1`).
   - **Fix**: Snapshot iteration in `setThreadLocals()` and atomic `toArray(new ThreadLocalAccessor<?>[0])` reverse loop in `DefaultScope.close()`.
2. **`ContextRegistry.registerContextAccessor()` & `registerThreadLocalAccessor()` concurrency races (3 races)**
   - **2a**: Conflicting `ContextAccessor` check-then-act race allowed duplicate overlapping registrations (`PROVEN_CAUSAL |Δ|=1` → `FIXED`).
   - **2b**: Duplicate `ThreadLocalAccessor` registration race for the same key (`PROVEN_CAUSAL |Δ|=1` → `FIXED`).
   - **2c**: Transient missing-accessor window during replacement (`remove()` followed by `add()`) caused concurrent readers to observe missing keys (`PROVEN_CAUSAL |Δ|=1` → `FIXED`).
   - **Fix**: Serialize write mutations on private locks while keeping reads lock-free, and replace existing `ThreadLocalAccessor` entries atomically in-place via `CopyOnWriteArrayList.set(i, accessor)`.
3. **`ContextWrappingTests` 5ms timeout flake & thread leaks**
   - Failed 30/30 seeds under `--queue-delay-max-ms 50` and leaked executor/worker threads across tests.
   - **Fix**: Increased timeouts to 5s, added `shutdownAndAwaitTermination(...)` in `finally`, and joined spawned threads.

## Verification
- `rewind prove --verify`: `FIXED` on all proven registry races
- `rewind check --seeds 200` (and `250` exhaustive on `DefaultContextSnapshotTests`): **0 failures across all valid runs** (95% CI < 1.5%)
- `./gradlew check --rerun-tasks`: **BUILD SUCCESSFUL** (24/24 tasks including `checkFormatMain`, `checkFormatTest`, `checkstyleMain`, `checkstyleTest`, `spotlessCheck`, `:context-propagation:test`, `:docs:test`)

</details>

#### #2 — Fix MDC test-order pollution and executor timeout/thread leaks in Slf4jThreadLocalAccessorTests
- **Branch:** `fix/slf4j-mdc-test-isolation-and-timeout` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Two independent test-flakiness bugs in `Slf4jThreadLocalAccessorTests` discovered and verified with Rewind (`rewind unleash`, `rewind check --queue-delay-max-ms 150`, and `rewind where`):

1. **Test-order MDC pollution (`[order_dependent_victim]`)**
   - `shouldCopyEntireMdcContentsToNewThread` and `shouldCopySelectedMdcContentsToNewThread` put keys (`key1`, `key2`, `key3`) into SLF4J `MDC` on the test thread and never cleared `MDC`.
   - `shouldDealWithEmptySelectedValues` relies on `key2` being absent initially (asserting `assertThat(value2InOtherThread.get()).isNull()` at line 142). When run after `shouldCopySelectedMdcContentsToNewThread` (or `shouldCopyEntireMdcContentsToNewThread`), it failed deterministically with `AssertionFailedError: expected: null but was: "value2"`.
   - **Rewind evidence**: `rewind unleash` (`tuscan_order`) produced a counterfactual twin proof (`failTwin=544df48ea6ac2627`, `passTwin=d59e143a90b1107d`, `replay=544df48ea6ac2627-2`).
   - **Fix**: Clear `MDC` in `@BeforeEach` / `@AfterEach`.

2. **100ms `CountDownLatch.await` timeout, ignored return value, and leaked `ExecutorService` threads**
   - `latch.await(100, TimeUnit.MILLISECONDS)` timed out under executor queue delay (`38/50` seeds failed under `--queue-delay-max-ms 150`, e.g., `b02cce1bd90a8c1e-2`), ignored the boolean return value, and `executorService.shutdown()` was not wrapped in `try-finally` or awaited.
   - **Fix**: Use `awaitLatch(...)` with a 5s timeout asserting `latch.await(...)` returns `true`, count down the latch in `finally`, and clean up the `ExecutorService` via `shutdownAndAwaitTermination(...)` in `finally`.

## Verification
- Order-reproducer 1 (`shouldCopySelectedMdcContentsToNewThread` then `shouldDealWithEmptySelectedValues`): `0/1` → `1/1` passed (`rewind check --no-cache`)
- Order-reproducer 2 (`shouldCopyEntireMdcContentsToNewThread` then `shouldDealWithEmptySelectedValues`): `1/1` passed (`rewind check --no-cache`)
- `rewind check --strategy all --detect-races --collection-shuffle --spurious-wakeups --stale-reads --queue-delay-max-ms 150 --seeds 200 --jobs 2 --no-cache`: **38/38** previously failing `(seed, strategy)` pairs passed; **200/200** distinct schedules passed (`failed == 0`, 95% CI < 1.5%)
- `./gradlew check --rerun-tasks --max-workers=2 --no-daemon`: **BUILD SUCCESSFUL** (24/24 tasks including `checkFormatTest`, `checkstyleTest`, `spotlessCheck`, `:context-propagation:test`, `:docs:test`)

</details>

### `Netflix/eureka` (fork `uhvesta/eureka`, 2 PRs)

#### #1 — Drain reprocess and acceptor queues before dispatching work in AcceptorExecutor
- **Branch:** `fix/acceptor-executor-drain-before-dispatch` -> `master` | **State:** `open` | **Date:** 2026-12-07

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a production-code concurrency race in `com.netflix.eureka.util.batcher.AcceptorExecutor` exposed by `AcceptorExecutorTest#testWhenBufferOverflowsOldestTasksAreRemoved`.

## Root Cause
`AcceptorRunner.assignSingleItemWork()` and `assignBatchWork()` acquire a worker request permit (`singleItemWorkRequests.tryAcquire(1)` / `batchWorkRequests.tryAcquire(1)`) and immediately dispatch from `pendingTasks` / `processingOrder` without first draining `reprocessQueue` and `acceptorQueue`.

When a producer overflows `maxBufferSize` (e.g. enqueuing tasks `0..3` with `maxBufferSize = 3`) and a worker requests work before the next outer loop iteration drains `acceptorQueue`, `AcceptorExecutor` dispatches stale `Task0` instead of draining `Task3` and evicting `Task0` first.

## Fix
Call `drainReprocessQueue(); drainAcceptorQueue();` immediately after acquiring the work-request permit in `assignSingleItemWork()` and `assignBatchWork()`.

## Verification
- **Before fix (`rewindjvm check --seeds 30 --strategy random`)**: 26 passed, 4 failed (`AssertionError: Expected: is <1> but: was <0>` at `AcceptorExecutorTest.java:117`, `decidingStep = 83259`, passing fork at step `83258`).
- **After fix**:
  - `rewindjvm check --seeds 200 --strategy random --max-steps 500000`: **200 passed, 0 failed**.
  - `rewindjvm check --seeds 200 --strategy pct --max-steps 500000`: **200 passed, 0 failed**.
  - Standard Gradle test: `./gradlew :eureka-core:test --tests "com.netflix.eureka.util.batcher.*"` **PASSED**.

</details>

#### #2 — Fix timing race in TimedSupervisorTaskTest#testSupervisorTaskAsPeriodicScheduledJobHappyCase
- **Branch:** `fix/timed-supervisor-task-test-race` -> `master` | **State:** `open` | **Date:** 2026-12-07

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a timing race in `TimedSupervisorTaskTest#testSupervisorTaskAsPeriodicScheduledJobHappyCase` discovered by RewindJVM deterministic concurrency testing.

## Root Cause
In `TimedSupervisorTaskTest.java:130-134`:
- `scheduler.schedule(supervisorTask, 0, TimeUnit.SECONDS)` runs `TestTask(1, false)` (~1s) and `TimedSupervisorTask` schedules the next periodic execution `4s` after completion (`~1s + 4s = 5s`).
- The test thread calls `Thread.sleep(5000)` concurrently and then immediately asserts `Assert.assertEquals(0, testTaskCounter.get())`.
- Whenever the first iteration finishes in `<= 1000ms` (or the test thread wakes slightly after `5000ms`), iteration #2 begins and increments `testTaskCounter` to `1` before the assertion executes (observed in RewindJVM run `7b044e89` at `t=13.006579s` vs `t=13.007376s`).

## Fix
- Wait deterministically (with a bounded deadline) for `testTaskSuccessfulCounter.get() >= 2` so at least two periodic executions complete.
- Call `scheduler.shutdown()` and `Assert.assertTrue(scheduler.awaitTermination(10, TimeUnit.SECONDS))` so no further periodic run is scheduled and any active run finishes before asserting `testTaskCounter == 0` and `testTaskInterruptedCounter == 0`.

## Verification
- **Before fix**:
  - `rewindjvm check --junit --granularity sync --seeds 5 --jobs 2`: 3/5 passed, 2/5 failed (`AssertionError: expected:<0> but was:<1>` at `TimedSupervisorTaskTest.java:134`).
  - `rewindjvm check --junit --granularity full --seeds 20 --jobs 2`: 14/20 passed, 6/20 failed (`AssertionError: expected:<0> but was:<1>` at `TimedSupervisorTaskTest.java:134`).
- **After fix**:
  - `./gradlew --no-daemon --max-workers=2 :eureka-client:test --tests com.netflix.discovery.TimedSupervisorTaskTest`: **PASSED**.
  - `rewindjvm check --junit --granularity full --seeds 100 --jobs 2`: **100/100 passed, 0 failed**.
  - `rewindjvm check --junit --granularity full --seeds 200 --jobs 2`: **200/200 passed, 0 failed**.

</details>

- **Un-PR'd `fix/*` branches:** `fix/snapshot`

### `Netflix/hollow` (fork `uhvesta/hollow`, 2 PRs)

#### #1 — Fix HollowConsumer refreshLock race, watcher/detector thread bugs, test port collisions, and protoadapter task wiring
- **Branch:** `fix/rewind-concurrency-and-gradle-hermeticity` -> `master` | **State:** `open` | **Date:** 2026-12-10

<details>
<summary>Full PR description & root cause</summary>

## Summary

Six distinct production concurrency, thread-lifecycle, port-collision, and Gradle task-wiring bugs discovered and verified in Netflix Hollow using Rewind (`rewind scan`, `rewind check`, `rewind prove`, `rewind check-build`, and Gradle auditors):

1. **`HollowConsumer.triggerRefreshTo(VersionInfo)` bypassed `refreshLock.writeLock()` (`HollowConsumer.java`)**
   - Unlike `triggerRefresh()`, `triggerRefreshTo(VersionInfo)` mutated `HollowClientUpdater` without holding `refreshLock.writeLock()`, allowing consumer versions to change while callers held `getRefreshLock()` (`readLock`).
   - **Causal proof**: `rewind prove --mode perturbation` → `PROVEN_PERTURBATION_CAUSAL` → after fix, `rewind prove --verify` → `FIXED` (`200/200` seeds passed).
2. **`HollowFilesystemAnnouncementWatcher` visibility race, FileTime granularity miss, and missing `Closeable`**
   - `latestVersion` was non-`volatile`, `Watch.run()` skipped updates within the same filesystem timestamp tick, and the watcher relied solely on `finalize()`.
   - **Causal proof**: `rewind prove` → `PROVEN_DETERMINISTIC` → `rewind prove --verify` → `FIXED` (`200/200` seeds passed).
3. **`StaleHollowReferenceDetector` duplicate monitor thread leak & `InterruptedException` busy-spin**
   - `startMonitoring()` was unsynchronized and never assigned `this.monitor`, spawning duplicate infinite daemon threads; `Monitor.run()` re-set the interrupt flag and kept looping into `Thread.sleep`, spinning at 100% CPU.
   - **Verification**: `200/200` seeds passed on `StaleHollowReferenceDetectorTest`.
4. **Non-`volatile` cross-thread fields & async snapshot cleanup leak**
   - Made `HollowDataHolder.currentAPI`, `HollowDataHolder.currentVersion`, and `HollowClientUpdater.forceDoubleSnapshot` `volatile`; moved `artifacts.markSnapshotPublishComplete()` into `finally` in `AbstractHollowProducer.publishSnapshotBlobAsync`.
5. **Parallel test port collisions (`HollowDiffUITest` port 17777, `HollowExplorerUIServerTest` port 7890)**
   - Exposed `getPort()` and switched both tests to ephemeral port `0`.
6. **Missing Gradle task dependency & input declaration in `hollow-protoadapter/build.gradle`**
   - Added `licenseFormatMain.dependsOn(compileMainProtos)` and `inputs.dir(protoIncludeDir)` on `compileMainProtos` / `compileTestProtos`.
   - **Verification**: `rewind check-build --seeds 10` passed `10/10`.

## Verification
- `rewind prove --verify`: `FIXED` on both proven bugs
- `rewind check --seeds 200`: `200/200` passed on all 3 new concurrency regression suites
- `rewind check-build --seeds 10`: `10/10` passed
- Full uninstrumented Gradle check: `./gradlew check` **BUILD SUCCESSFUL** (`2436` tests, `0` failures, `0` errors)

</details>

#### #2 — Enforce monotonic version floor in VersionMinterWithCounter
- **Branch:** `fix/version-minter-monotonic-floor` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

### Root Cause
`VersionMinterWithCounter#mint()` formats wall-clock `new Date()` (`yyyyMMddHHmmss`) concatenated with `versionCounter.incrementAndGet() % 1000` and has no monotonic floor:
1. Under a backward wall-clock / NTP jump, a later `mint()` produces a version `V2 < V1`, breaking Hollow's ascending-version invariant and delta transition chains (causing `FailedTransitionTest` to fail `14/15` seeds under `--clock-chaos`).
2. If more than 1000 versions are minted within the same second, `versionCounter % 1000` wraps back to `000` and produces `V2 < V1` (or duplicates).
3. If `versionCounter` overflows `Integer.MAX_VALUE`, `% 1000` produces a negative suffix that throws `NumberFormatException` in `Long.parseLong`.

### Impact
- Backward wall-clock jumps or >1000 mints/sec produce non-monotonic or duplicate state versions, corrupting Hollow producer/consumer transitions (`FailedTransitionTest` fails `14/15` schedules under `--clock-chaos`).

### Fix
- Maintain `private static final AtomicLong lastVersion = new AtomicLong();` (matching `versionCounter`'s `static` scope) and enforce monotonicity via `lastVersion.updateAndGet(prev -> Math.max(prev + 1, candidate))`.
- Use `Math.floorMod(versionCounter.incrementAndGet(), 1000)` so the 3-digit counter suffix is always non-negative in `[0, 999]`.
- Add unit tests in `VersionMinterWithCounterTest` covering backward clock jumps, >1000 mints/sec, and monotonicity across instances.

### Verification
- **Before fix** (`JAVA_HOME=/Library/Java/JavaVirtualMachines/jdk-17.0.5.jdk/Contents/Home rewind check --cp "$HOLLOW_TEST_CP" --agent-jar "$AGENT" --junit --granularity sync --strategy all --clock-chaos --seeds 15 --jobs 2 --no-cache -- com.netflix.hollow.api.consumer.FailedTransitionTest`):
  - `1/15` passed, `14/15` failed (`validRuns=15`, `targetPass=1`, `targetFailure=14` with `AssertionError`).
- **After fix**:
  - `./gradlew :hollow:test --tests com.netflix.hollow.api.consumer.FailedTransitionTest --tests com.netflix.hollow.api.producer.VersionMinterWithCounterTest --no-daemon --max-workers=2 -PtestJavaVersion=17 --rerun-tasks`: `BUILD SUCCESSFUL`.
  - `JAVA_HOME=/Library/Java/JavaVirtualMachines/jdk-17.0.5.jdk/Contents/Home rewind check --cp "$HOLLOW_TEST_CP" --agent-jar "$AGENT" --junit --granularity sync --strategy all --clock-chaos --seeds 200 --jobs 2 --no-cache -- com.netflix.hollow.api.consumer.FailedTransitionTest`: **`200/200` passed, `0` failed** (`validRuns=200`, `targetPass=200`, `targetFailure=0`).

</details>

### `Netflix/dgs-framework` (fork `uhvesta/dgs-framework`, 1 PRs)

#### #1 — Use monotonic clock (measureTime) in CoroutineDataFetcherTest
- **Branch:** `fix/coroutine-test-monotonic-clock` -> `master` | **State:** `open` | **Date:** 2026-12-09

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Replace wall-clock `kotlin.system.measureTimeMillis` (`System.currentTimeMillis()`) with monotonic `kotlin.time.measureTime` (`TimeSource.Monotonic`) when measuring elapsed execution duration (`concurrentTime` / `singleTime`) in `CoroutineDataFetcherTest`.

## Why
`System.currentTimeMillis()` is non-monotonic and can jump backward or forward due to NTP adjustments, DST, or VM clock skew, which can produce negative or distorted elapsed durations (e.g. `-3222L` vs `500L`) and fail the `isCloseTo` assertion. `kotlin.time.measureTime` uses the monotonic clock (`System.nanoTime()`), making elapsed duration measurements immune to wall-clock jumps.

## Verification
- Detected with Rewind `--clock-chaos` perturbation (`run 7690f15a` / `0a1bac8c`: `Expecting actual: -3222L to be close to: 500L`).
- Verified fix passes `rewind jvm check` across 100 seeds with `--clock-chaos --listdir-shuffle --hermetic-fs --gc-chaos --test-order-seed 42 --check-state-leak --scrub-env` (`100 passed, 0 failed`).
- Verified `./gradlew :graphql-dgs:test --tests com.netflix.graphql.dgs.CoroutineDataFetcherTest :graphql-dgs:ktlintCheck` passes.

</details>

- **Un-PR'd `fix/*` branches:** `fix/basetype-for-source`, `fix/fix-controller-advice`, `fix/programmatic-resolver-instrumentation`, `fix/rename-server-webexchange-context-filter`, `fix/subscription`, `fix/subscription-query`, `fix/user-defined-objectprovider`, `fix/2030`, `fix/2059`, `fix/2208`, `fix/2358-batchloaderregistry-dispatch`, `fix/2371-invocationtargetexception`

### `JCTools/JCTools` (fork `uhvesta/JCTools`, 1 PRs)

#### #1 — Guard clone() and writeObject() against concurrent key removal in NonBlockingHashMap variants
- **Branch:** `fix/nbhm-clone-and-serialize-concurrent-remove` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Root Cause

In `NonBlockingHashMap`, `NonBlockingIdentityHashMap`, and `NonBlockingHashMapLong`, both `clone()` and `writeObject()` iterate over `keySet()` / `keySetLong()` and call `get(K)` for each key without checking whether `get(K)` returned `null`:

```java
for (TypeK K : keySet())
{
    final TypeV V = get(K);  // Do an official 'get'
    t.put(K, V);             // Throws NullPointerException if K was concurrently removed
}
```

When another thread concurrently removes key `K` via `CAS_val` (`UNSAFE.compareAndSwapObject`) between iterating `keySet()` and calling `get(K)`:
1. **`clone()`** passes `V == null` to `t.put(K, null)`, immediately throwing `NullPointerException`.
2. **`writeObject()`** writes `(K, null)` into the `ObjectOutputStream`, causing `readObject()` to throw `NullPointerException` on `put(K, null)` (or in `NonBlockingHashMapLong`, prematurely hitting the `K == NO_KEY && V == null` end-of-stream sentinel and silently truncating the rest of the map when key `0L` is concurrently removed).

## Fix

- Skip entries where `get(K) == null` in both `clone()` and `writeObject()` across `NonBlockingHashMap`, `NonBlockingIdentityHashMap`, and `NonBlockingHashMapLong`.
- Add concurrent regression tests in `NBHMCloneConcurrencyTest` covering `clone()` across all three map types and `writeObject()`/`readObject()` under concurrent `remove()`.

## Verification

- **Before fix (Rewind deterministic schedule search with `Unsafe` CAS hooks)**:
  - `cloneShouldNotThrowNpeOnConcurrentRemove`: `14/50` failing schedules (`java.lang.NullPointerException`), `decidingStep = 1627` (`T1 MEM_WRITE unsafe.compareAndSwapObject at NonBlockingHashMap.java:220`).
  - `serializeShouldNotThrowNpeOnConcurrentRemove`: `17/50` failing schedules (`java.lang.NullPointerException`), `decidingStep = 1226` (`T1 MEM_WRITE unsafe.compareAndSwapObject at NonBlockingHashMap.java:220`).
- **After fix (Rewind)**: `0/200` failures (`200/200` valid distinct schedules passed under `--strategy all --seeds 200`, including replaying all 14 and 17 previously failing seeds) across all 4 tests in `NBHMCloneConcurrencyTest`.
- **Uninstrumented suite**: `mvn -T 1 -pl jctools-build,jctools-core test -Dtest=NBHMCloneConcurrencyTest,NBHMRemoveTest,NBHMReplaceTest,NonBlockingHashMapLongZeroKeyTest,NBHM_Tester2,NBHML_Tester2,NBHMID_Tester2` passed.

</details>

### `ktorio/ktor` (fork `uhvesta/ktor`, 1 PRs)

#### #1 — ktor-io: Fix CloseToken.wrapCause() dropping cause when CopyableThrowable.createCopy() returns null
- **Branch:** `fix/close-token-null-copy` -> `main` | **State:** `open` | **Date:** 2026-12-07

<details>
<summary>Full PR description & root cause</summary>

## Summary
- In `CloseToken.wrapCause()`, `CopyableThrowable<*>.createCopy()` can legitimately return `null` (for example, `JobCancellationException.createCopy()` returns `null` whenever `kotlinx.coroutines` debug mode / `-ea` is disabled, which is the default in production JVMs).
- Previously, `when (origin) { is CopyableThrowable<*> -> origin.createCopy() ... }` returned `null` directly instead of falling back to the `CancellationException` or `wrap(origin)` branches.
- As a result, cancelling a `ByteChannel` with a `JobCancellationException` in non-debug JVMs (without `-ea`) caused `closedCause` to return `null`, `readByte()` to throw `EOFException`, and `writeByte()` to throw `ClosedWriteChannelException` instead of `CancellationException` (reproduced by running `WriterReaderTest.testWriterOnCancelled` and `WriterReaderTest.testReaderOnCancelled` without `-ea`).

## Fix
- Try `origin.createCopy()` first, and if it returns `null`, fall through to the `CancellationException` / `wrap(origin)` handling.
- Add unit tests in `ByteChannelTest` covering `CopyableThrowable` `CancellationException` and `IOException` instances whose `createCopy()` returns `null`.

## Verification
- Uninstrumented JUnit without `-ea`: `WriterReaderTest` (8/8 passed) and `ByteChannelTest` (15/15 passed) — previously `WriterReaderTest` failed 2/8 without `-ea`.
- `rewindjvm check --junit --granularity sync --seeds 100 --jobs 2` (without `-ea`): `WriterReaderTest` 100/100 passed, `ByteChannelTest` 100/100 passed.
- `./gradlew --no-daemon --max-workers=2 :ktor-io:jvmTest :ktor-io:lintKotlinCommonMain :ktor-io:lintKotlinCommonTest`: passed.

</details>

### `mongodb/mongo-java-driver` (fork `uhvesta/mongo-java-driver`, 1 PRs)

#### #1 — Fix thread race in DefaultServerMonitorTest and infinite thread recursion in AsyncCallbackSupplierTest
- **Branch:** `fix/unit-test-thread-races` -> `main` | **State:** `open` | **Date:** 2026-12-09

<details>
<summary>Full PR description & root cause</summary>

Discovered while running deterministic concurrency verification with RewindJVM against `:driver-core` unit tests:

1. **`AsyncCallbackSupplierTest.PredefinedResultAsyncCallbackSupplier.get` (`AsyncCallbackSupplierTest.java:358`)**:
   - `whenCompleteGetThrows()` constructs `PredefinedResultAsyncCallbackSupplier(Consumer<SingleResultCallback<Object>> asyncGet)` expecting `asyncGet` to throw `exception` on the spawned thread.
   - Line 358 called `get(callback)` (recursive self-call spawning a new `Thread` forever) instead of `get.accept(callback)`. Because `waitForCompletion()` only joined the initial `thread` reference, the test returned early while threads continued spawning infinitely in the background.
   - Fix: invoke `get.accept(callback)`.

2. **`DefaultServerMonitorTest.closeShouldNotSendStateChangedEvent` (`DefaultServerMonitorTest.java:116-140`)**:
   - `mockConnection` did not stub `getDescription()` / `getInitialServerDescription()`, causing `DefaultServerMonitor$ServerMonitor.logAndNotifyHeartbeatStarted()` (`DefaultServerMonitor.java:328`) to throw `NullPointerException` before `mockConnection.open(...)` (`Thread.sleep(100)`) was ever reached.
   - `lookupServerDescription()` caught the NPE and returned `unknownConnectingServerDescription`, and whenever `ServerMonitor` reached `DefaultServerMonitor.java:209` before `monitor.close()` ran on the main thread, `sdamProvider.get().monitorUpdate(...)` flipped `stateChanged` to `true` (failing 20/20 deterministic schedules).
   - Additionally, `Thread.sleep(100)` was an unsynchronized wall-clock race against `monitor.close()`, and `ServerMonitor` was not joined before `assertFalse(stateChanged.get())`.
   - Fix: stub `getDescription()` and `getInitialServerDescription()`, synchronize `open()` entry and interruption deterministically with `CountDownLatch`es, and `join()` the monitor thread before asserting `stateChanged` is `false`.

### Verification
- `rewindjvm check --junit --granularity sync --seeds 100 --jobs 2` on `AsyncCallbackSupplierTest`: 100/100 passed (previously timed out in 60s due to infinite thread spawning).
- `rewindjvm check --junit --granularity sync --seeds 100 --jobs 2` on `DefaultServerMonitorTest`: 100/100 passed (previously 0/20 passed).
- `./gradlew --no-daemon --max-workers=2 -PskipCryptVerify=true :driver-core:checkstyleTest :driver-core:spotlessCheck :driver-core:test --tests com.mongodb.internal.connection.DefaultServerMonitorTest --tests com.mongodb.internal.function.AsyncCallbackSupplierTest`: passed.

</details>

### `temporalio/sdk-java` (fork `uhvesta/sdk-java`, 1 PRs)

#### #1 — Fix async Tally metrics flush race in ActivityWorkerPayloadLimitsTest
- **Branch:** `fix/activity-worker-payload-limits-metrics-flush` -> `main` | **State:** `open` | **Date:** 2026-12-08

<details>
<summary>Full PR description & root cause</summary>

## Summary
- In `ActivityWorkerPayloadLimitsTest.runOneActivityTask()`, `RootScopeBuilder.reportEvery(Duration.ofMillis(1))` buffers recorded counters on Tally's background `ScheduledExecutorService` thread.
- `aResultOverThePayloadErrorLimitFailsTheActivityRetryably()` asserted `reporter.assertCounter(...)` immediately after `runOneActivityTask(...)` returned without closing `metricsScope` or polling, creating a race with the 1ms background flush thread.
- Closing `metricsScope` in a `finally` block inside `runOneActivityTask()` synchronously flushes buffered metrics via `ScopeImpl.reportLoopIteration()` and shuts down Tally's background executor cleanly.

## Verification
- Diagnosed with RewindJVM (`rewindjvm check --seeds 20 --jobs 2` failed 20/20 before fix; verified deterministic replay via `rewindjvm replay 435f8ff0`).
- After fix: `rewindjvm check --seeds 100 --jobs 2` passed **100/100** and `./gradlew :temporal-sdk:test --tests io.temporal.internal.worker.ActivityWorkerPayloadLimitsTest` passed.

</details>

- **Un-PR'd `fix/*` branches:** `fix/omes-docker-sdk-pat`, `fix/schedule-interceptor-list-race`, `fix/schedule-interceptor-visibility`, `fix/sticky-worker-shutdown-race`, `fix/temporal-customizer-ordering`

### `spring-projects/spring-security` (fork `uhvesta/spring-security`, 1 PRs)

#### #1 — Fix AOT hint registration for type-level @PreAuthorize/@PostAuthorize
- **Branch:** `fix/aot-type-level-pre-post-authorize-hints` -> `main` | **State:** `open` | **Date:** 2026-12-09

<details>
<summary>Full PR description & root cause</summary>

## Summary
- `PrePostAuthorizeExpressionBeanHintsRegistrar.extractSecurityExpressions(Class<?>)` previously only iterated over `clazz.getDeclaredMethods()`, completely missing type-level `@PreAuthorize` and `@PostAuthorize` annotations when a class has no declared methods (e.g., `PreAuthorizeOnClass`, `PostAuthorizeOnClass`, or subclasses inheriting methods) or when every declared method overrides the annotation (`PreAuthorizeOnTypeAndMethod`, `PostAuthorizeOnTypeAndMethod`).
- The 4 existing type-level tests in `PrePostAuthorizeHintsRegistrarTests` only passed under Gradle because JaCoCo's instrumentation injects a synthetic `$jacocoInit()` method on every class, causing the method loop to fall back to the enclosing class annotation. Running `PrePostAuthorizeHintsRegistrarTests` without JaCoCo (plain JUnit or `rewindjvm`) failed 4/11 tests deterministically.

## Fix
- Scan `clazz` directly via `MergedAnnotations.from(clazz, MergedAnnotations.SearchStrategy.TYPE_HIERARCHY, RepeatableContainers.none())` for `PreAuthorize` and `PostAuthorize` before iterating `clazz.getDeclaredMethods()`.

## Verification
- Plain JVM (no JaCoCo): `PrePostAuthorizeHintsRegistrarTests` went from 7/11 passing (4 failing) to 11/11 passing.
- `rewindjvm check --seeds 100`: 100/100 passing.
- `./gradlew :spring-security-core:test :spring-security-core:checkForProhibitedDependencies`: BUILD SUCCESSFUL.

</details>

### `micrometer-metrics/tracing` (fork `uhvesta/tracing`, 1 PRs)

#### #1 — Fix lost-update race in SimpleBaggageManager.createSimpleBaggage
- **Branch:** `fix/simple-baggage-manager-lost-update-race` -> `main` | **State:** `open` | **Date:** 2026-12-07

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a lost-update concurrency race in `io.micrometer.tracing.test.simple.SimpleBaggageManager.createSimpleBaggage(String)`.

## Root Cause
`createSimpleBaggage` previously called:
```java
ThreadLocal<Set<SimpleBaggageInScope>> baggages = baggagesByContext.getOrDefault(current, ThreadLocal.withInitial(HashSet::new));
baggagesByContext.put(current, baggages);
```
When two threads sharing a `TraceContext` call `createSimpleBaggage` concurrently, both can miss the initial `getOrDefault`, allocate distinct `ThreadLocal` instances, and overwrite each other's map entry in `put()`, silently losing baggage created by the first thread (`getBaggage(...).get()` returns `null`).

## Fix
Replace `getOrDefault` + `put` with atomic `get` + `putIfAbsent` in `SimpleBaggageManager.createSimpleBaggage` (and use `get` in `getAllBaggageForCtx` / `baggageForName`).

## Verification
- **Before fix (`rewindjvm check --strategy random --seeds 30`)**: 5 passed, 25 failed (`AssertionFailedError: expected: "v1" but was: null`, `decidingStep = 157`, 10/10 identical `rewindjvm replay`, passing fork at step `156`).
- **After fix**:
  - `rewindjvm check --junit --seeds 200 --strategy random SimpleBaggageManagerTests`: **200 passed, 0 failed**.
  - `rewindjvm check --junit --seeds 200 --strategy pct SimpleBaggageManagerTests`: **200 passed, 0 failed**.
  - Standard Gradle test: `./gradlew :micrometer-tracing-test:test`: **BUILD SUCCESSFUL**.

</details>

### `Netflix/zuul` (fork `uhvesta/zuul`, 1 PRs)

#### #1 — Fix putIfAbsent return-value race in PerServerConnectionPool.getPoolForEventLoop
- **Branch:** `fix/per-server-connection-pool-putifabsent-race` -> `master` | **State:** `open` | **Date:** 2026-12-07

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a production-code concurrency race in `com.netflix.zuul.netty.connectionpool.PerServerConnectionPool.getPoolForEventLoop(EventLoop)` that can orphan pooled connections on concurrent initialization.

## Root Cause
`getPoolForEventLoop(EventLoop)` called `connectionsPerEventLoop.putIfAbsent(eventLoop, pool)` and discarded its return value, returning the newly allocated `pool` instead of the winning entry already stored in `connectionsPerEventLoop`. Any thread losing the race receives an unregistered `Deque<PooledConnection>`, causing connections released into it to be orphaned from subsequent `acquire`, `drain`, and `shutdown` operations.

## Fix
Capture `existing = connectionsPerEventLoop.putIfAbsent(eventLoop, newPool)` and return `existing != null ? existing : newPool`.

## Verification
- **Before fix (`rewindjvm check --junit --seeds 30 --strategy random`)**: 10 passed, 20 failed (`decidingStep = 53` at `PerServerConnectionPool.java:232`, 10/10 identical `rewindjvm replay`, passing fork at step `52`).
- **After fix**:
  - `rewindjvm check --junit --seeds 200 --strategy random`: **200 passed, 0 failed**.
  - `rewindjvm check --junit --seeds 30 --strategy pct`: **30 passed, 0 failed**.
  - Standard Gradle test: `./gradlew :zuul-core:test --tests com.netflix.zuul.netty.connectionpool.PerServerConnectionPoolConcurrencyTest --tests com.netflix.zuul.netty.connectionpool.PerServerConnectionPoolTest`: **BUILD SUCCESSFUL**.

</details>

- **Un-PR'd `fix/*` branches:** `fix/strip-x-forwarded-host`

### `ben-manes/caffeine` (fork `uhvesta/caffeine`, 0 PRs)

_No PRs or `fix/*` branches recorded on this fork._

### `apache/commons-lang` (fork `uhvesta/commons-lang`, 0 PRs)

_No PRs or `fix/*` branches recorded on this fork._

## Python Repositories

### `omnilib/aiosqlite` (fork `uhvesta/aiosqlite`, 7 PRs)

#### #1 — Fix close/stop deadlock, worker thread leak, and flaky smoke tests
- **Branch:** `fix/close-stop-deadlock-thread-leak-and-flaky-tests` -> `main` | **State:** `closed` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

1. **Fix concurrent `close()` / `stop()` deadlock** (`aiosqlite/core.py`)
   - **Root cause**: `Connection.stop()` unconditionally enqueued a new `(future, close_and_stop)` sentinel onto `self._tx` even if the worker thread had already been stopped or exited, and `Connection.close()` entered `self._execute(self._conn.close)` + `self.stop()` without coordinating concurrent `close()` calls or a prior `db.stop()`. Concurrent `await asyncio.gather(db.close(), db.close())` or `db.stop(); await db.close()` hung forever waiting on an unconsumed future.
   - **Fix**: Made `Connection.stop()` idempotent (tracks `self._stop_queued`, caches/reuses `self._stop_future` for the running loop, and skips queuing if `_thread` never started), and made `Connection.close()` coordinate concurrent callers via `self._close_future` while safely awaiting an already-initiated `stop()`.

2. **Fix worker thread leak on `close()` and `_connect()` failure/cancellation** (`aiosqlite/core.py`)
   - **Root cause**: `_connection_worker_thread` resolved `future` before breaking out of its loop and returning, `close()` never joined `self._thread`, and `_connect()`'s `except BaseException:` called `self.stop()` without awaiting the stop future or joining `self._thread`.
   - **Fix**: Added `_join_thread()` and awaited/joined `self._thread` in both `close()` and `_connect()`'s `except BaseException:` cleanup path.

3. **Fix flaky smoke tests & add regression tests** (`aiosqlite/tests/smoke.py`)
   - `SmokeTest.test_cursor_on_closed_connection_loop`: catch `(sqlite3.ProgrammingError, ValueError)` since concurrent tasks racing with `db.close()` can observe either `sqlite3.ProgrammingError` (cursor operated on closed sqlite3 connection) or `ValueError("Connection closed")`.
   - `SmokeTest.test_fetch_all`: add `order by k` (and assert `[(10,), (16,), (24,)]`) so results do not depend on unspecified SQL row order.
   - Added `test_close_concurrent` (`asyncio.gather(db.close(), db.close())`), `test_stop_then_close` (`db.stop(); await db.close()`), and thread-exit assertions (`self.assertFalse(db._thread.is_alive())`).

## Rewind & Test Verification

### Before Fix
- `asyncio.gather(db.close(), db.close())` & `db.stop(); await db.close()`: timed out (`TimeoutError`) in plain Python; `test_close_concurrent` hit `3/5` `instrumentationAbort` (virtual-timeout deadlock) under Rewind `--seeds 5`
- `aiosqlite/tests/smoke.py::SmokeTest::test_close_twice` (with `assertFalse(db._thread.is_alive())`): **1/20 failed** under Rewind (`validRuns: 20`, `decidingStep: 179`, `eventHash: sha256:402137bc08b8f8d0e1309b64d2cfbfeb5943916c52c9d646e44e102a19bc9318`)
- `aiosqlite/tests/smoke.py::SmokeTest::test_cursor_on_closed_connection_loop`: **25/30 failed** under Rewind (`validRuns: 30`, `decidingRange: [5011, 5011]`, `passingForkStep: 5010`, `eventHash: sha256:280cd5c2d1e8a92626014a7307c9f442b4a83f2b33b9ab55458042b1a6db46a1`)
- `aiosqlite/tests/smoke.py::SmokeTest::test_fetch_all`: **4/5 failed** under `pytest --rewind --rewind-sql-row-shuffle` (seeds 0, 1, 2, 4 failed; seed 3 passed)

### After Fix
- `aiosqlite/tests/smoke.py::SmokeTest::test_close_twice`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
- `aiosqlite/tests/smoke.py::SmokeTest::test_close_concurrent`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
- `aiosqlite/tests/smoke.py::SmokeTest::test_stop_then_close`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
- `aiosqlite/tests/smoke.py::SmokeTest::test_cursor_on_closed_connection_loop`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
- `aiosqlite/tests/smoke.py::SmokeTest::test_fetch_all`: **5/5 passed** under `pytest --rewind --rewind-sql-row-shuffle` (seeds 0..4)
- Uninstrumented suite: `python -m aiosqlite.tests` (**32/32 OK**) and `python -m pytest aiosqlite/tests/smoke.py` (**32 passed, 4 subtests passed**)

</details>

#### #2 — Fix close/stop deadlock and worker thread leak
- **Branch:** `fix/close-stop-deadlock-and-thread-leak` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

1. **Fix concurrent `close()` / `stop()` deadlock** (`aiosqlite/core.py`)
   - **Root cause**: `Connection.stop()` unconditionally enqueued a new `(future, close_and_stop)` sentinel onto `self._tx` even if the worker thread had already been stopped or exited, and `Connection.close()` entered `self._execute(self._conn.close)` + `self.stop()` without coordinating concurrent `close()` calls or a prior `db.stop()`. Concurrent `await asyncio.gather(db.close(), db.close())` or `db.stop(); await db.close()` hung forever waiting on an unconsumed future.
   - **Fix**: Made `Connection.stop()` idempotent (tracks `self._stop_queued`, caches/reuses `self._stop_future` for the running loop, and skips queuing if `_thread` never started), and made `Connection.close()` coordinate concurrent callers via `self._close_future` while safely awaiting an already-initiated `stop()`.

2. **Fix worker thread leak on `close()` and `_connect()` failure/cancellation** (`aiosqlite/core.py`)
   - **Root cause**: `_connection_worker_thread` resolved `future` before breaking out of its loop and returning, `close()` never joined `self._thread`, and `_connect()`'s `except BaseException:` called `self.stop()` without awaiting the stop future or joining `self._thread`.
   - **Fix**: Added `_join_thread()` and awaited/joined `self._thread` in both `close()` and `_connect()`'s `except BaseException:` cleanup path.

3. **Regression tests** (`aiosqlite/tests/smoke.py`)
   - Added `test_close_concurrent` (`asyncio.gather(db.close(), db.close())`) and `test_stop_then_close` (`db.stop(); await db.close()`).
   - Added `not db._thread.is_alive()` assertions in `test_close_twice` and `test_connect_base_exception`.

## Rewind & Test Verification

- **Before fix**:
  - `asyncio.gather(db.close(), db.close())` & `db.stop(); await db.close()`: timed out (`TimeoutError`) in plain Python; `test_close_concurrent` hit `3/5` `instrumentationAbort` under Rewind `--seeds 5`
  - `aiosqlite/tests/smoke.py::SmokeTest::test_close_twice` (checking `not db._thread.is_alive()`): **1/20 failed** under Rewind (`validRuns: 20`, `decidingStep: 179`, `eventHash: sha256:402137bc08b8f8d0e1309b64d2cfbfeb5943916c52c9d646e44e102a19bc9318`)
- **After fix**:
  - `aiosqlite/tests/smoke.py::SmokeTest::test_close_twice`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
  - `aiosqlite/tests/smoke.py::SmokeTest::test_close_concurrent`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
  - `aiosqlite/tests/smoke.py::SmokeTest::test_stop_then_close`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
  - Uninstrumented suite: `python -m aiosqlite.tests` (**32/32 OK**) and `python -m pytest aiosqlite/tests/smoke.py` (**32 passed, 4 subtests passed**)

</details>

#### #3 — Fix race in test_cursor_on_closed_connection_loop
- **Branch:** `fix/cursor-closed-connection-loop-race` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fix flaky `SmokeTest.test_cursor_on_closed_connection_loop` (`aiosqlite/tests/smoke.py`).

- **Root cause**: `test_cursor_on_closed_connection_loop` schedules 100 `cursor.fetchall()` tasks concurrently with `db.close()` and only caught `sqlite3.ProgrammingError`. Depending on task scheduling, tasks running after `db.close()` sets `self._running = False` raise `ValueError("Connection closed")` instead of `sqlite3.ProgrammingError`.
- **Fix**: Catch `(sqlite3.ProgrammingError, ValueError)`.

## Rewind & Test Verification

- **Before fix**:
  - `aiosqlite/tests/smoke.py::SmokeTest::test_cursor_on_closed_connection_loop`: **25/30 failed** under Rewind (`validRuns: 30`, `decidingRange: [5011, 5011]`, `passingForkStep: 5010`, `eventHash: sha256:280cd5c2d1e8a92626014a7307c9f442b4a83f2b33b9ab55458042b1a6db46a1`)
- **After fix**:
  - `aiosqlite/tests/smoke.py::SmokeTest::test_cursor_on_closed_connection_loop`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
  - Uninstrumented suite: `python -m aiosqlite.tests` (**30/30 OK**) and `python -m pytest aiosqlite/tests/smoke.py` (**30 passed, 4 subtests passed**)

</details>

#### #4 — Add ORDER BY k in test_fetch_all for deterministic row order
- **Branch:** `fix/test-fetch-all-deterministic-order` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fix row-order dependency in `SmokeTest.test_fetch_all` (`aiosqlite/tests/smoke.py`).

- **Root cause**: `test_fetch_all` executed `select k from test_fetch_all where k < 30` without an `ORDER BY` clause and asserted exact list equality `[(10,), (24,), (16,)]`, relying on unspecified SQL row order.
- **Fix**: Add `order by k` to the query and assert `[(10,), (16,), (24,)]`.

## Rewind & Test Verification

- **Before fix**:
  - `aiosqlite/tests/smoke.py::SmokeTest::test_fetch_all`: **4/5 failed** under `pytest --rewind --rewind-sql-row-shuffle` (seeds 0, 1, 2, 4 failed; seed 3 passed)
- **After fix**:
  - `aiosqlite/tests/smoke.py::SmokeTest::test_fetch_all`: **5/5 passed** under `pytest --rewind --rewind-sql-row-shuffle` (seeds 0..4) and **0/200 failed** under Rewind (`--sql-row-shuffle --seeds 200 --jobs 2`, `passed: 200`, `validRuns: 200`, `targetPass: 200`)
  - Uninstrumented suite: `python -m aiosqlite.tests` (**30/30 OK**) and `python -m pytest aiosqlite/tests/smoke.py` (**30 passed, 4 subtests passed**)

</details>

#### #5 — Fix worker thread crash when caller event loop closes
- **Branch:** `fix/worker-thread-closed-loop` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fix unhandled `RuntimeError: Event loop is closed` in `_connection_worker_thread` (`aiosqlite/core.py`).

- **Root cause**: When a caller's event loop is closed before `_connection_worker_thread` finishes executing an operation (e.g., a cancelled task or `stop()` on a loop that subsequently closes), `future.get_loop().call_soon_threadsafe(set_result, future, result)` raises `RuntimeError: Event loop is closed`. The surrounding `except BaseException as e:` handler immediately tries `future.get_loop().call_soon_threadsafe(set_exception, future, e)` on the same closed loop, raising an uncaught `RuntimeError` that kills the background worker thread and deadlocks all subsequent operations on other loops (or skips breaking on `_STOP_RUNNING_SENTINEL`).
- **Fix**: Added `_dispatch_future_callback()` to catch `RuntimeError` when `call_soon_threadsafe` targets an already-closed loop, and separated `function()` execution from callback dispatch so `_STOP_RUNNING_SENTINEL` always exits the loop cleanly and the worker thread stays alive for other loops.
- **Regression test**: Added `SmokeTest.test_closed_loop_does_not_crash_worker_thread` in `aiosqlite/tests/smoke.py`.

## Rewind & Test Verification

- **Before fix**:
  - `aiosqlite/tests/smoke.py::SmokeTest::test_closed_loop_does_not_crash_worker_thread`:
    - Rewind (`--seeds 30 --no-warm-pool`): **1/30 failed** (`seed 23`, run `6287767f2f42963e`, `TimeoutError`, `decidingStep: 147`, `passingForkStep: 146`)
    - `rewind prove 6287767f2f42963e --no-warm-pool --deciding-step 147`: **`PROVEN_CAUSAL`** (`causeKind=single_schedule_switch`, `minimalDiffSize=1`, `commonPrefixSteps=170`)
    - Uninstrumented pytest: failed with `TimeoutError` and `PytestUnhandledThreadExceptionWarning: RuntimeError: Event loop is closed` in `_connection_worker_thread`
- **After fix**:
  - `rewind prove --verify`: **`FIXED`** (`3/3` valid passes reaching pivot sites)
  - `rewind check --runtime python --runner pytest --jobs 2 --seeds 200 -- aiosqlite/tests/smoke.py::SmokeTest::test_closed_loop_does_not_crash_worker_thread`: **0/200 failed** (`passed: 200`, `validRuns: 200`, 95% CI UB `< 1.5%`, including previously failing seed 23)
  - Uninstrumented suite: `.venv/bin/pytest aiosqlite/tests/smoke.py` (**31 passed**) and `.venv/bin/python -m aiosqlite.tests` (**31/31 OK**)

</details>

#### #6 — Close opened sqlite3.Connection when _connect is cancelled
- **Branch:** `fix/connect-cancel-connection-leak` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fix leaked `sqlite3.Connection` when `Connection._connect()` is cancelled (`aiosqlite/core.py`).

- **Root cause**: `Connection._connect()` queues `(future, self._connector)` onto `self._tx` and awaits `future`. When the connecting task is cancelled before `self._connection = await future` completes, `self._connection` remains `None`. `except BaseException:` calls `self.stop()`, whose `close_and_stop` callback sees `self._connection is None` and exits without closing the `sqlite3.Connection` returned by `self._connector()` (and if `self._connector()` had not run yet, it still opens and leaks a connection).
- **Fix**: Wrap `self._connector` in a `self`-free `open_connection()` helper inside `_connect()` that checks a `cancelled` flag and records `opened_conn`. On `BaseException`, mark `cancelled = True` and queue `close_opened_connection()` onto `self._tx` before `self.stop()` so any opened `sqlite3.Connection` is deterministically closed on the worker thread before shutdown (and without retaining a reference cycle to `self`, preserving `__del__` `ResourceWarning`).
- **Regression test**: Added `SmokeTest.test_connect_cancel_closes_opened_connection` in `aiosqlite/tests/smoke.py`.

## Rewind & Test Verification

- **Before fix**:
  - `aiosqlite/tests/smoke.py::SmokeTest::test_connect_cancel_closes_opened_connection`:
    - Rewind (`--seeds 30 --no-warm-pool`): **30/30 failed** (first failure: `seed 0`, run `5da7e825da3c3ca6`, `AssertionError: False is not true : opened sqlite3.Connection was leaked on cancel`)
    - Uninstrumented pytest: failed with `AssertionError: False is not true : opened sqlite3.Connection was leaked on cancel`
- **After fix**:
  - `rewind check --runtime python --runner pytest --jobs 2 --seeds 200 -- aiosqlite/tests/smoke.py::SmokeTest::test_connect_cancel_closes_opened_connection`: **0/200 failed** (`passed: 200`, `validRuns: 200`, 95% CI UB `< 1.5%`, including re-running all 30 previously failing seeds)
  - `rewind check --detect-races --detect-check-then-act --seeds 30 --no-warm-pool`: **0/30 failed** (`passed: 30`, `validRuns: 30`)
  - Uninstrumented suite: `.venv/bin/pytest aiosqlite/tests/smoke.py` (**31 passed**) and `.venv/bin/python -m aiosqlite.tests` (**31/31 OK**)

</details>

#### #7 — Add ORDER BY i in backup smoke tests for deterministic row order
- **Branch:** `fix/test-backup-deterministic-order` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Root Cause

Both `SmokeTest.test_backup_aiosqlite` and `SmokeTest.test_backup_sqlite` execute `SELECT * FROM foo` without an `ORDER BY` clause and assert exact list equality against `[(1, "hello"), (2, "world")]`.

Per the SQL standard and SQLite documentation, a `SELECT` query without `ORDER BY` has no guaranteed row ordering. Under Rewind's `--sql-row-shuffle` perturbation (which shuffles unordered query results while preserving queries with `ORDER BY`), both tests fail with:
`AssertionError: Lists differ: [(2, 'world'), (1, 'hello')] != [(1, 'hello'), (2, 'world')]`.

## Fix

Add `ORDER BY i` to both `SELECT * FROM foo` queries in `test_backup_aiosqlite` and `test_backup_sqlite`.

## Reproduction & Verification (Rewind)

- **Before fix**:
  - `rewind check --runtime python --sql-row-shuffle --seeds 10 -- aiosqlite/tests/smoke.py::SmokeTest::test_backup_aiosqlite`: failed **1/10** (seed 9, run `d6395536a5f5a3d3`, `Lists differ: [(2, 'world'), (1, 'hello')] != [(1, 'hello'), (2, 'world')]`).
  - `rewind check --runtime python --sql-row-shuffle --seeds 10 -- aiosqlite/tests/smoke.py::SmokeTest::test_backup_sqlite`: failed **1/10** (seed 9, run `496095d5f18b4528`).
- **After fix**:
  - `rewind check --runtime python --sql-row-shuffle --seeds 200 --no-cache -- aiosqlite/tests/smoke.py::SmokeTest::test_backup_sqlite`: **200/200 passed, 0 failed** (`valid=200`, `200 distinct schedules`, 95% CI failure rate < 1.5%, previously failing seed 9 passing).
  - `rewind check --runtime python --sql-row-shuffle --seeds 10 --no-cache -- aiosqlite/tests/smoke.py::SmokeTest::test_backup_aiosqlite`: **10/10 passed, 0 failed** (previously failing seed 9 passing).
  - Uninstrumented `pytest aiosqlite/tests/smoke.py`: green.

</details>

### `agronholm/anyio` (fork `uhvesta/anyio`, 6 PRs)

#### #1 — Fix BlockingPortal shutdown deadlock when task raises BaseException
- **Branch:** `fix/blocking-portal-shutdown-deadlock` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Track per-event-loop cross-thread futures in `AsyncIOBackend` (`_LoopSyncState`) and close them with `RunFinishedError` when `AsyncIOBackend.run` / `TestRunner.__exit__` tears down, preventing `run_sync_from_thread` and `run_async_from_thread` from hanging forever in `f.result()` if the event loop unwinds and closes before queued `call_soon_threadsafe` callbacks execute.
- Synchronize `BlockingPortal` state and pending futures (`_lock`, `_pending_futures`), mark `_event_loop_thread_id = None` before waking the caller on a non-`Exception` `BaseException` in `BlockingPortal._call_func`, and resolve any remaining pending futures with `RuntimeError("This portal is not running")` in `BlockingPortal.__aexit__`.
- Unskip `TestBlockingPortal.test_raise_baseexception_from_task` in `tests/test_from_thread.py`.

## Root Cause (Rewind `PROVEN_CAUSAL` Proof)
- **Verdict**: `PROVEN_CAUSAL` (`causeKind: single_schedule_switch`, `commonPrefixSteps: 817`, `minimalDiffSize: 1`, `necessityProven: true`, `sufficiencyProven: true`)
- **Pivot step**: `decidingStep = 775`
- **Explanation**: At step 775 (after 817 identical prefix events), scheduling `T1` (`shared_op` at `src/anyio/from_thread.py:283`, `future.set_exception(exc)`) instead of `T0` (`shared_op` at `src/anyio/_backends/_asyncio.py:2724`, `f.result()`) switches the outcome from deadlock (`Deadlock detected at step 1496: T0(holds=[], waits=cond:5)`) to `PASS`.
- When a task in `BlockingPortal._call_func` raised a non-`Exception` `BaseException`, `T1` woke `T0` via `future.set_exception(exc)` before unwinding and closing the event loop. `T0` exited `with start_blocking_portal(...)`, entered `finally: portal.call(portal.stop, ...)`, saw `loop.is_closed() == False`, queued `wrapper` via `loop.call_soon_threadsafe(wrapper)`, and blocked forever in `f.result()` when `T1` closed the loop and dropped queued `_ready` callbacks.

## Verification
- Uninstrumented: `pytest tests/test_from_thread.py` (308 passed, 1 pre-existing xfailed).
- Rewind deterministic check (`--seeds 200 --jobs 2 --strategy all --step-cost-ns 100000 --no-cache` on `TestBlockingPortal::test_raise_baseexception_from_task`): **200/200 passed**, 0 failed (`validRuns=200`).

</details>

#### #2 — Fix BlockingPortal task cancellation when stop() runs before task starts
- **Branch:** `fix/blocking-portal-cancel-on-stop` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fix a race in `BlockingPortal._call_func()` where cancelling a `Future` returned by `start_task_soon()` silently fails to cancel the underlying async task if `portal.stop()` runs before `_call_func()` begins executing.

## Root Cause
`BlockingPortal.stop()` sets `self._event_loop_thread_id = None`. `_call_func()` previously captured `event_loop_thread_id = self._event_loop_thread_id` at coroutine start. If `stop()` ran between `start_task_soon()` scheduling `_call_func()` and `_call_func()` starting, `event_loop_thread_id` was captured as `None`, so `callback()` skipped both cancellation branches and never called `scope.cancel()`, causing `BlockingPortal.__aexit__` to hang waiting on the uncancelled task.

Since `_call_func()` always executes on the portal's event loop thread, capturing `get_ident()` directly avoids reading `None` after `stop()`.

## Verification
- **Rewind baseline (before fix)**:
  `rewind check --runtime python --venv .venv --jobs 2 --strategy all --seeds 30 -- tests/test_from_thread.py::TestBlockingPortal::test_start_task_soon_cancel_racing_with_stop[asyncio]`
  -> `30 schedules (30 distinct, python): 28 passed, 2 failed` (`pct-sync` seeds 2 and 27, `TimeoutError` in `BlockingPortal.__aexit__`).
- **Rewind verification (after fix)**:
  `rewind check --runtime python --venv .venv --jobs 2 --strategy all --seeds 200 --no-cache -- tests/test_from_thread.py::TestBlockingPortal::test_start_task_soon_cancel_racing_with_stop[asyncio]`
  -> `re-ran 2 previously failing (seed, strategy) pair(s) first (seeds: 27, 2): 2 passed; 200 schedules (200 distinct, python): 200 passed, 0 failed (95% CI: failure rate < 1.5%)`.
- **Uninstrumented pytest**:
  `.venv/bin/pytest tests/test_from_thread.py` -> `308 passed, 4 skipped, 1 xfailed`.

</details>

#### #3 — Fix concurrent eviction, KeyError, and maxsize bugs in AsyncLRUCacheWrapper
- **Branch:** `fix/lru-cache-concurrent-eviction` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fix concurrency and eviction bugs in `anyio.functools.AsyncLRUCacheWrapper.__call__()` when multiple tasks invoke an async `@lru_cache` concurrently with a finite `maxsize` or failing calls.

## Root Cause
`AsyncLRUCacheWrapper.__call__()` previously stored in-flight placeholders `(initial_missing, lock, None)` inside the same LRU `OrderedDict` (`cache_entry`) used for completed cached values:
1. A concurrent miss on another key could call `cache_entry.popitem(last=False)` and evict an in-flight entry while waiters were blocked on its lock, causing `KeyError` on `cache_entry[key][0]` (for example after a failure/cancellation or subsequent eviction).
2. When an evicted in-flight call completed, assigning `cache_entry[key] = (value, None, expires_at)` bypassed the `maxsize` check and caused the cache to grow past `maxsize`.
3. If the wrapped coroutine raised or was cancelled, `self._currsize` had already been incremented (or an existing entry evicted) and the `initial_missing` entry remained in `cache_entry`.

The fix separates per-key in-flight locks (`in_flight`) from completed cached entries (`cache_entry`), enforces `maxsize` eviction right before inserting a completed value, cleans up `in_flight` in `finally`, and re-checks cache/in-flight state under the lock.

## Verification
- **Rewind baseline (before fix)**:
  `rewind check --runtime python --venv .venv --jobs 2 --strategy all --seeds 30 -- -k 'asyncio and not uvloop and not eager and (test_concurrent_maxsize_respected or test_concurrent_eviction_after_failure or test_concurrent_eviction_while_waiting)' tests/test_functools.py`
  -> `30 schedules (30 distinct, python): 0 passed, 30 failed` (`KeyError: (1,)` and `AssertionError: assert 2 >= (2 + 1)`).
- **Rewind verification (after fix)**:
  `rewind check --runtime python --venv .venv --jobs 2 --strategy all --seeds 200 --no-cache -- -k 'asyncio and not uvloop and not eager and (test_concurrent_maxsize_respected or test_concurrent_eviction_after_failure or test_concurrent_eviction_while_waiting)' tests/test_functools.py`
  -> `re-ran 30 previously failing (seed, strategy) pair(s) first: 30 passed; 200 schedules (200 distinct, python): 200 passed, 0 failed (95% CI: failure rate < 1.5%)`.
- **Uninstrumented pytest**:
  `.venv/bin/pytest tests/test_functools.py` -> `152 passed`.

</details>

#### #4 — Fix TCPSocketListener.accept() hanging on concurrent aclose() on asyncio
- **Branch:** `fix/tcp-listener-accept-aclose-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fix a race condition in `TCPSocketListener.accept()` on the `asyncio` backend where calling `aclose()` concurrently with `accept()` causes `accept()` to hang indefinitely instead of raising `ClosedResourceError`.

## Root Cause
`TCPSocketListener.accept()` checked `if self._closed: raise ClosedResourceError` *before* `await AsyncIOBackend.checkpoint()`, then entered `CancelScope()` and called `await self._loop.sock_accept(self._raw_socket)` without re-checking `self._closed`.

When `aclose()` ran while `accept()` was suspended at its initial `checkpoint()`:
1. `aclose()` set `self._closed = True`, observed `self._accept_scope is None`, and yielded at its own `checkpoint()`.
2. `accept()` resumed, set `self._accept_scope`, and registered a reader in `sock_accept(self._raw_socket)`.
3. `aclose()` resumed and closed `self._raw_socket`, leaving `accept()` blocked forever on a closed file descriptor.

Re-checking `if self._closed: raise ClosedResourceError` after `await AsyncIOBackend.checkpoint()` (and converting `OSError` to `ClosedResourceError` when `self._closed` is set, matching `UNIXSocketListener`) closes the race window.

## Verification
- **Rewind baseline (before fix)**:
  `rewind check --runtime python --venv .venv --jobs 2 --strategy all --seeds 30 -- -k 'test_accept_concurrent_aclose and asyncio and not uvloop and not eager and IPv4' tests/test_sockets.py`
  -> `30 schedules (30 distinct, python): 0 passed, 30 failed` (`TimeoutError`).
- **Rewind verification (after fix)**:
  `rewind check --runtime python --venv .venv --jobs 2 --strategy all --seeds 200 --no-cache -- -k 'test_accept_concurrent_aclose and asyncio and not uvloop and not eager and IPv4' tests/test_sockets.py`
  -> `re-ran 30 previously failing (seed, strategy) pair(s) first: 30 passed; 200 schedules (200 distinct, python): 200 passed, 0 failed (95% CI: failure rate < 1.5%)`.
- **Uninstrumented pytest**:
  `.venv/bin/pytest -k 'test_accept_concurrent_aclose' tests/test_sockets.py` -> `8 passed` (all asyncio/uvloop/eager/trio IPv4/IPv6 variants).
  `.venv/bin/pytest -k 'TestTCPListener' tests/test_sockets.py` -> `176 passed`.

</details>

#### #5 — Fix silent item loss when MemoryObjectReceiveStream.receive() is cancelled after handoff
- **Branch:** `fix/memory-stream-cancel-item-loss` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Root Cause

In `MemoryObjectReceiveStream.receive()`, a waiting receiver registers `(receive_event, receiver)` in `self._state.waiting_receivers` and awaits `receive_event.wait()`.

When `MemoryObjectSendStream.send_nowait()` (or `send()`) runs before the receiver has a pending cancellation, it pops the waiter, assigns `receiver.item = item`, and calls `receive_event.set()`. If the receiver task is subsequently cancelled before resuming from `await receive_event.wait()` (for example via native `asyncio.Task.cancel()` or a concurrent timeout/cancellation), `receive_event.wait()` raises `CancelledError` and `receiver.item` is silently dropped — the sender succeeded, the receiver did not receive it, and neither the buffer nor any other waiting receiver ever sees the item.

## Fix

- In `MemoryObjectReceiveStream.receive()`, catch `BaseException` around `await receive_event.wait()`: if `receiver.item` was already assigned before cancellation was delivered, forward the item to the next eligible waiter in `self._state.waiting_receivers` or put it back at the front of `self._state.buffer` (`appendleft`) to preserve FIFO ordering before re-raising.
- In `MemoryObjectReceiveStream.receive_nowait()`, only pull from `waiting_senders` when `len(self._state.buffer) <= self._state.max_buffer_size` so re-queued items respect `max_buffer_size`.
- Use `self._waiters.discard(receive_event)` in `finally`.

## Reproduction & Verification (Rewind)

- **Before fix**: `rewind check --runtime python --seeds 12 -- tests/streams/test_memory.py::test_cancel_receiver_after_send_preserves_item[asyncio]` failed **12/12** seeds with `WouldBlock` (item lost after cancellation; run `c1ceb5cbc333f558-2`, `decidingStep=0`).
- **After fix**:
  - `rewind check --runtime python --seeds 200 --no-cache -- tests/streams/test_memory.py::test_cancel_receiver_after_send_preserves_item[asyncio]`: **200/200 passed, 0 failed** (`valid=200`, `200 distinct schedules`, 95% CI failure rate < 1.5%, all 12 previously failing seeds passing).
  - Uninstrumented `pytest tests/streams/test_memory.py`: **104 passed** (0 failed).

</details>

#### #6 — Fix CapacityLimiter deadlock when concurrent tasks wait for the same borrower on asyncio
- **Branch:** `fix/capacity-limiter-duplicate-borrower-deadlock` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Root Cause

On the asyncio backend, `CapacityLimiter._wait_queue` was an `OrderedDict[Any, asyncio.Event]` keyed by `borrower`.

When two or more tasks concurrently wait in `acquire_on_behalf_of(same_borrower)` while the limiter has no free tokens:
1. The second waiter overwrites the first waiter's `asyncio.Event` in `self._wait_queue[borrower]`, orphaning the first waiter's event so it **deadlocks forever** (whereas Trio wakes both sequentially as the borrower releases).
2. Cancelling either waiter runs `self._wait_queue.pop(borrower, None)`, which can remove the *other* waiter's event and deadlock it as well.

## Fix

- Key `CapacityLimiter._wait_queue` by the unique `asyncio.Event` (`OrderedDict[asyncio.Event, Any]`) so concurrent waiters for the same borrower never overwrite each other's wakeup events or clobber each other on cancellation.
- Update `_notify_next_waiter()` (and reuse it from `total_tokens.setter`) to scan waiting entries in FIFO order and wake eligible waiters whose `borrower` is not currently in `self._borrowers` while spare capacity exists, matching Trio semantics.

## Reproduction & Verification (Rewind)

- **Before fix**: `rewind check --runtime python --seeds 10 -- tests/test_synchronization.py::TestCapacityLimiter::test_concurrent_waiters_same_borrower[asyncio]` failed **10/10** seeds with waiter deadlock (run `4af7580f1f9ea84d-2`, `decidingStep=0`; Trio passed).
- **After fix**:
  - `rewind check --runtime python --seeds 200 --no-cache -- tests/test_synchronization.py::TestCapacityLimiter::test_concurrent_waiters_same_borrower[asyncio]`: **200/200 passed, 0 failed** (`valid=200`, `200 distinct schedules`, 95% CI failure rate < 1.5%, all 10 previously failing seeds passing).
  - Uninstrumented `pytest tests/test_synchronization.py -k TestCapacityLimiter`: **66 passed** (0 failed, both `asyncio` and `trio`).

</details>

### `Tinche/aiofiles` (fork `uhvesta/aiofiles`, 5 PRs)

#### #1 — Fix race condition and assertion typo in test_filetask_async_context_aexit
- **Branch:** `fix/filetask-async-context-aexit-race` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Wait for `file_opened` (`asyncio.Event`) right after `file_ref = file_ctx._obj` before running `asyncio.wait_for(task, timeout=cancel_time)` in `test_filetask_async_context_aexit`, preventing `wait_for` from cancelling `task` before `aioopen` completes (which left `file_ref` as `None` and failed with `AttributeError: 'NoneType' object has no attribute 'closed'` under timeout chaos).
- Fix `assert task.cancelled` (always-truthy method reference) to `assert task.cancelled()`.

## Verification
- Uninstrumented: `pytest tests/threadpool/test_open.py` (5/5 passed).
- Rewind deterministic check (`--seeds 200 --jobs 2 --strategy all --timeout-chaos --no-cache`): **200/200 passed**, 0 failed (`validRuns=200`).

</details>

#### #2 — Eliminate hardcoded port 30001 and wall-clock threshold in test_slow_file
- **Branch:** `fix/test-slow-file-hardcoded-port` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Replace hardcoded port `30001` for `spam_server` / `spam_client` (and `unused_tcp_port` for `file_server`) with `unused_tcp_port_factory()` bound to `127.0.0.1`, eliminating `OSError: address already in use` bind collisions under parallel runs.
- Coordinate `open_started` / `spam_progressed` `asyncio.Event`s so `spam_client` runs concurrently while `serve_file` is blocked in `sync_open`, and replace the brittle wall-clock `assert counter > 30` threshold with `await asyncio.wait_for(spam_progressed.wait(), timeout=5)` and `assert counter >= 1`.
- Use connected loopback sockets (`socket.create_connection` + `asyncio.open_connection(sock=...)`) so non-blocking connect callbacks do not contend under deterministic event-loop scheduling.

## Verification
- Uninstrumented: `pytest tests/threadpool/test_concurrency.py` (1/1 passed).
- Rewind deterministic check (`--seeds 200 --jobs 2 --no-cache`): **200/200 passed**, 0 failed (`validRuns=200`).

</details>

#### #3 — Isolate mutating tests in test_os.py using tmp_path
- **Branch:** `fix/test-os-shared-fixture-corruption` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Use pytest's `tmp_path` fixture across all mutating tests in `tests/test_os.py` (`test_remove`, `test_unlink`, `test_mkdir_and_rmdir`, `test_rename`, `test_renames`, `test_replace`, `test_islink`, `test_link`, `test_symlink`, `test_readlink`, `test_listdir_*`, `test_scantdir_empty_dir`, `test_scandir_*`, and `test_access`) instead of creating, renaming, linking, or deleting files and directories inside the shared checked-in `tests/resources/` directory.
- Prevents parallel test workers from corrupting `tests/resources/test_file1.txt` or colliding on shared temporary filenames/directories; `git diff tests/resources/` remains empty.

## Verification
- Uninstrumented: `pytest tests/test_os.py` (37 passed, 1 platform-skipped `test_sendfile_file` on macOS).
- Rewind deterministic check (`--seeds 200 --jobs 2 --strategy pos --no-cache`): **200/200 passed**, 0 failed (`validRuns=200`).
- Verified `git diff tests/resources/` is empty.

</details>

#### #4 — Serialize SpooledTemporaryFile rollover across concurrent async operations
- **Branch:** `fix/spooled-temp-file-rollover-race` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a concurrency and check-then-act race in `AsyncSpooledTemporaryFile` (`src/aiofiles/tempfile/temptypes.py`) and `cond_delegate_to_executor` (`src/aiofiles/threadpool/utils.py`) when multiple coroutines concurrently write or operate on a spooled temporary file across the `max_size` rollover boundary.

## Root Cause
- `AsyncSpooledTemporaryFile.write()`, `writelines()`, `_check()`, and `cond_delegate_to_executor` read `self._file._rolled` without synchronization before acting on the underlying `SpooledTemporaryFile`, and `rollover()`/`fileno()` delegated directly to `run_in_executor`.
- When concurrent `write()`/`writelines()`/`rollover()`/`fileno()` calls cross `max_size` simultaneously, multiple executor threads execute stdlib `SpooledTemporaryFile.rollover()` concurrently, crashing with `AttributeError: 'SpooledTemporaryFile' object has no attribute '_TemporaryFileArgs'` and wiping buffered data (`read()` returning `b''` / `tell() == 0`).
- Similarly, `cond_delegate_to_executor` methods (`read`, `tell`, `flush`, `seek`, etc.) could run synchronously on the event-loop thread against `self._file` while an executor thread was replacing and detaching/closing the in-memory buffer during `rollover()`.

## Fix
- Add an `asyncio.Lock` (`_rollover_lock`) and in-flight rollover future tracking (`_rollover_fut`, shielded on cancellation via `asyncio.shield`) on `AsyncSpooledTemporaryFile`.
- Serialize `rollover()`, `fileno()`, unrolled `write()`/`writelines()` + `_check()`, and unrolled `cond_delegate_to_executor` checks against any in-flight rollover; once `_file._rolled` is `True` and no rollover is in flight, normal operations release the lock before delegating to the executor.
- Add regression test `test_spooled_temporary_file_concurrent_rollover` covering concurrent binary `write`, `writelines` + `rollover` in text mode, and concurrent `write`/`tell`/`flush`/`fileno`.

## Verification
- **Before fix**: Uninstrumented `pytest tests/test_tempfile.py -k test_spooled_temporary_file_concurrent_rollover` fails deterministically with `AttributeError: 'SpooledTemporaryFile' object has no attribute '_TemporaryFileArgs'` (and data loss on concurrent writes).
- **After fix**:
  - 50/50 uninstrumented `pytest` runs of `test_spooled_temporary_file_concurrent_rollover` passed.
  - Full uninstrumented `pytest` suite passed (`279 passed, 14 skipped`).
  - `rewind check --runtime python --venv .venv --jobs 2 --detect-races --detect-check-then-act --check-resource-leaks --seeds 200 -- tests/test_tempfile.py::test_spooled_temporary_file_concurrent_rollover` passed `200/200` (`failed == 0`, 95% CI upper bound `1.5%`).

</details>

#### #5 — Clean up opened files and temp resources when executor open is cancelled
- **Branch:** `fix/cancel-open-resource-leak` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a cancellation resource leak in `aiofiles.open()`, `aiofiles.tempfile` (`NamedTemporaryFile`, `TemporaryFile`, `SpooledTemporaryFile`, `TemporaryDirectory`), and `AiofilesContextManager` when a task is cancelled while the underlying synchronous open/create call is running in or has just returned from the executor.

## Root Cause
- `_open`, `_temporary_file`, `_spooled_temporary_file`, and `_temporary_directory` awaited `loop.run_in_executor(executor, cb)` directly.
- If the task was cancelled after `cb()` started or finished in the thread-pool worker (before the task resumed with the result), `asyncio` discarded the Future's return value, leaking the open file descriptor (emitting `ResourceWarning: unclosed file`) and/or leaving temporary files/directories uncleaned on disk.
- In addition, `AiofilesContextManager.__aexit__` could lose its executor `__exit__` task or leave `_obj` set if re-cancelled before the executor future started, and `AiofilesContextManagerTempDir.__aenter__` re-awaited `_coro` instead of delegating to `await self`.

## Fix
- Add `run_in_executor_with_cleanup` and `cleanup_in_executor` in `src/aiofiles/base.py` to synchronize ownership between the executor worker and the awaiting coroutine via a `threading.Lock`, ensuring `close()` (for files) or `cleanup()` (for `TemporaryDirectory`) runs if the await aborts.
- Shield `AiofilesContextManager.__aexit__` executor cleanup and clear `_obj` beforehand.
- Update `_open`, `_temporary_file`, `_spooled_temporary_file`, `_temporary_directory`, and `AiofilesContextManagerTempDir.__aenter__` to use the cleanup helper and clean up if wrapping fails.
- Add regression tests `test_open_cancel_no_resource_leak` (`tests/threadpool/test_open.py`) and `test_tempfile_cancel_no_resource_leak` (`tests/test_tempfile.py`).

## Verification
- **Before fix**:
  - Uninstrumented `pytest tests/threadpool/test_open.py -k test_open_cancel_no_resource_leak` fails with `ResourceWarning: unclosed file`.
  - `rewind check --runtime python --venv .venv --jobs 2 --check-resource-leaks --seeds 30 -- tests/threadpool/test_open.py::test_open_cancel_no_resource_leak` failed `30/30` (run `18eb388a9aa8ba46`).
- **After fix**:
  - Full uninstrumented `pytest` suite passed (`280 passed, 14 skipped`).
  - `rewind check --runtime python --venv .venv --jobs 2 --check-resource-leaks --detect-races --detect-check-then-act --seeds 200 -- tests/threadpool/test_open.py::test_open_cancel_no_resource_leak tests/test_tempfile.py::test_tempfile_cancel_no_resource_leak` passed `200/200` (`failed == 0`, 95% CI upper bound `1.5%`).

</details>

### `agronholm/apscheduler` (fork `uhvesta/apscheduler`, 5 PRs)

#### #1 — [3.x] Fix wall-clock TOCTOU timer bug in TornadoScheduler
- **Branch:** `fix/tornado-monotonic-call-later` -> `3.x` | **State:** `open` | **Date:** 2026-12-09

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Fix a wall-clock TOCTOU timer delay inflation bug in `TornadoScheduler._start_timer` (`src/apscheduler/schedulers/tornado.py`).
- Previously, `self._ioloop.add_timeout(timedelta(seconds=wait_seconds), self.wakeup)` delegated to `IOLoop.add_timeout` -> `BaseAsyncIOLoop.call_at`, which calls `self.time()` (`time.time()`, non-monotonic wall clock) twice (once to compute `when = self.time() + wait_seconds`, once to compute `max(0, when - self.time())`). Calling `self._ioloop.call_later(wait_seconds, self.wakeup)` exhibits the same TOCTOU bug because `IOLoop.call_later` also delegates through `self.call_at(self.time() + delay, ...)`.
- A backward wall-clock jump (e.g., NTP step) between those two `self.time()` calls inflates `when - self.time()` by seconds and stalls job execution.
- When `self._ioloop` exposes `asyncio_loop` (`BaseAsyncIOLoop` / Tornado 5+), schedule directly with `asyncio_loop.call_later(wait_seconds, self.wakeup)` (monotonic loop clock; cancelled identically via `self._ioloop.remove_timeout(self._timeout)` -> `timeout.cancel()`), falling back to `self._ioloop.call_later(wait_seconds, self.wakeup)` for legacy/custom `IOLoop` implementations without `asyncio_loop`.
- Add regression tests in `tests/test_schedulers.py::TestTornadoScheduler` covering monotonic `asyncio_loop.call_later` usage (ensuring `IOLoop.time()` is not called) and legacy `IOLoop.call_later` fallback.

## Verification
- **Before fix**: `rewind py check --venv .venv --clock-chaos --seeds 20 --jobs 2 -- tests/test_schedulers.py::TestTornadoScheduler::test_add_live_job` -> 8 passed, 12 failed (both with `add_timeout` and with `IOLoop.call_later`).
- **After fix**:
  - `rewind py check --venv .venv --clock-chaos --seeds 100 --jobs 2 -- tests/test_schedulers.py::TestTornadoScheduler::test_add_live_job` -> 100 passed, 0 failed.
  - `rewind py check --venv .venv --clock-chaos --seeds 20 --jobs 2 -- tests/test_schedulers.py::TestTornadoScheduler` -> 20 passed, 0 failed.
  - `.venv/bin/pytest tests/test_schedulers.py -k TestTornadoScheduler` -> 8 passed.
  - `.venv/bin/pytest tests/test_executors.py -k tornado` -> 2 passed.

</details>

#### #2 — Fix AsyncScheduler max_concurrent_jobs and run_job lost-wakeup deadlocks
- **Branch:** `fix/rewind-async-scheduler-deadlocks` -> `master` | **State:** `open` | **Date:** 2026-12-11

<details>
<summary>Full PR description & root cause</summary>

## Summary

Two production async lost-wakeup / deadlock bugs discovered and verified in `AsyncScheduler` (`src/apscheduler/_schedulers/async_.py`) using Rewind:

1. **Lost wakeup / permanent deadlock in `AsyncScheduler._run_job()` + `_process_jobs()` when `max_concurrent_jobs` is reached**
   - `_run_job()` awaited `self.data_store.release_job(...)` before removing `job` from `self._running_jobs` in its outer `finally:` block. With any async event broker that yields during `publish(JobReleased)` (e.g., Redis, Asyncpg, Psycopg, MQTT), `check_queue_capacity` observed `len(self._running_jobs) == max_concurrent_jobs`, skipped `wakeup_event.set()`, and deadlocked `_process_jobs` with queued jobs never acquired.
   - **Fix**: Call `self._running_jobs.discard(job)` before each `await self.data_store.release_job(...)` (keeping `discard` in `finally:` as a safety net). Added regression test `TestAsyncScheduler.test_max_concurrent_jobs_async_event_broker`.
2. **Lost `JobReleased` / permanent deadlock in `AsyncScheduler.run_job()`**
   - `run_job()` subscribed a `JobReleased` listener checking `if event.job_id == job_id:` while `job_id` was still `None` before `await self.add_job(...)` returned. If the job completed and emitted `JobReleased` before `add_job()` returned, the listener missed the event and `run_job()` hung permanently at `await job_complete_event.wait()`.
   - **Fix**: Buffer `released_job_ids: set[UUID]` while `job_id is None`, and only await `job_complete_event.wait()` if `job_id not in released_job_ids`. Added regression test `TestAsyncScheduler.test_run_job_completes_before_add_job_returns`.

## Verification
- Pre-fix: both regression tests reproduced deadlock reliably (19/20 and 20/20 Rewind seeds + plain pytest).
- Post-fix:
  - `rewind check`: `20/20` passed across all 3 concurrency tests (`test_max_concurrent_jobs`, `test_max_concurrent_jobs_async_event_broker`, `test_run_job_completes_before_add_job_returns`).
  - Uninstrumented pytest: `348 passed, 2 skipped, 0 failed`.

</details>

#### #3 — Fix lost schedule wakeup from stale wakeup_deadline in AsyncScheduler._process_schedules
- **Branch:** `fix/process-schedules-stale-wakeup-deadline` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fixes a race / lost-wakeup bug in `AsyncScheduler._process_schedules()` (`src/apscheduler/_schedulers/async_.py`).

### Root Cause
`_process_schedules()` kept `wakeup_deadline` from the previous sleep cycle across loop iterations and did not reset `wakeup_deadline` or `wakeup_event` before `await self.data_store.get_next_schedule_run_time()`.
When `get_next_schedule_run_time()` yields across `await` (e.g., async database datastores), a concurrent `add_schedule()` or `ScheduleUpdated` delivered after the query snapshot and before `get_next_schedule_run_time()` returns compares `event_.next_fire_time < wakeup_deadline` against the **stale** previous `wakeup_deadline` (which is earlier than the newly added fire time). `schedule_added_or_modified()` then skips `wakeup_event.set()`, and `_process_schedules()` overwrites `wakeup_deadline` with `None` (or a later fire time) and sleeps indefinitely or past the new schedule.
Additionally, when `wakeup_deadline` was `None`, `ScheduleAdded`/`ScheduleUpdated` with `next_fire_time=None` could trigger unnecessary wakeups.

### Fix
- Reset `wakeup_deadline = None` and `wakeup_event = anyio.Event()` right before `await self.data_store.get_next_schedule_run_time()`.
- Only wake up in `schedule_added_or_modified()` when `event_.next_fire_time` is non-`None` and earlier than `wakeup_deadline` (or `wakeup_deadline` is `None`).
- Added regression test `TestAsyncScheduler.test_add_schedule_during_get_next_schedule_run_time`.

### Verification
- Pre-fix: `rewind check --seeds 20 -- tests/test_schedulers.py -k test_add_schedule_during_get_next_schedule_run_time` failed **20/20** (`TimeoutError` / lost wakeup); uninstrumented `pytest` failed **1/1**.
- Post-fix:
  - `rewind check --runtime python --seeds 200 --jobs 2 -- tests/test_schedulers.py -k test_add_schedule_during_get_next_schedule_run_time`: **200/200 passed**, **0 failed** (including re-running all 20 previously failing seeds; 95% CI upper bound `0.0149`).
  - Uninstrumented `pytest -m "not external_service"`: **401 passed, 2 skipped, 0 failed**.

</details>

#### #4 — Fix MemoryDataStore running_jobs double-decrement, concurrent release KeyError, and index cleanup
- **Branch:** `fix/memory-datastore-concurrency-and-cleanup` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fixes several state-corruption and concurrency bugs in `MemoryDataStore` (`src/apscheduler/datastores/memory.py`):

1. **Double-decrement of `task.running_jobs` on expired lease + missed `start_deadline`**:
   - In `acquire_jobs()`, when an acquired job's lease had expired (`job.acquired_until < now`) it decremented `task.running_jobs -= 1` without clearing `job.acquired_by` / `job.acquired_until`. If `job.start_deadline < now` also held, `release_job()` saw `job.acquired_by` still truthy and decremented `task.running_jobs` a second time, driving `running_jobs` negative (e.g. `-1`) and breaking `max_running_jobs` enforcement.
   - **Fix**: Clear `job.acquired_by = None` and `job.acquired_until = None` immediately when reclaiming an expired lease in `acquire_jobs()`.
2. **Concurrent `cleanup()` / `release_job()` / `acquire_jobs()` `KeyError` and `AssertionError`**:
   - `release_job()` and `cleanup()` yielded on `await self._event_broker.publish(...)` across multiple releases while `_jobs_by_id.pop(result.job_id)` raised `KeyError` on any overlapping release of the same job.
   - **Fix**: Atomically pop `stored_job = self._jobs_by_id.pop(result.job_id, None)` at the start of `release_job()` (returning early if already released), clear `stored_job.acquired_by`/`acquired_until`, and snapshot `(job, job.acquired_by)` in `cleanup()` before awaiting releases.
3. **Iteration over `self._schedules` across `await` in `cleanup()`**:
   - Snapshot `list(self._schedules)` before releasing expired schedule leases across `await self._event_broker.publish(...)`.
4. **Leaked entries in `_schedules_by_task_id` on `remove_schedules()`**:
   - Remove deleted schedules from `self._schedules_by_task_id`.

### Regression Tests
Added in `tests/test_datastores.py`:
- `test_memory_store_expired_lease_missed_deadline_running_jobs`
- `test_memory_store_concurrent_cleanup_and_release_job`
- `test_memory_store_remove_schedules_cleans_task_index`

### Verification
- Pre-fix: `rewind check --seeds 20 -- tests/test_datastores.py -k test_memory_store_` failed **20/20**; uninstrumented `pytest` failed **3/3**.
- Post-fix:
  - `rewind check --runtime python --seeds 200 --jobs 2 -- tests/test_datastores.py -k test_memory_store_`: **200/200 passed**, **0 failed** (including re-running all 20 previously failing seeds; 95% CI upper bound `0.0149`).
  - Uninstrumented `pytest -m "not external_service"`: **403 passed, 2 skipped, 0 failed**.

</details>

#### #5 — Fix thread-safety race on BaseEventBroker._subscriptions
- **Branch:** `fix/eventbroker-subscription-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Root Cause

`BaseEventBroker._subscriptions` is mutated without synchronization in `subscribe()` and `unsubscribe()`, while `publish_local()` iterates directly over `self._subscriptions.values()`.

When synchronous callers (e.g., `Scheduler.subscribe()` returning a `LocalSubscription` whose `unsubscribe()` runs on the caller thread, or sync callbacks running in `to_thread.run_sync()`) call `subscribe()` or `unsubscribe()` concurrently with `publish_local()` on the event loop thread:
- `publish_local()` crashes with `RuntimeError: dictionary changed size during iteration`, and
- `_subscriptions` suffers unsynchronized cross-thread data races (including potential double-delivery of `one_shot` subscriptions).

## Reproduction & Verification (Rewind)

- **Before fix**: `rewind check --runtime python --detect-races --seeds 10 -- tests/test_eventbrokers.py::test_concurrent_subscribe_unsubscribe_publish` failed **10/10** seeds with `RuntimeError: dictionary changed size during iteration` at `src/apscheduler/eventbrokers/base.py:76` (run `28879fa129cce378`, `decidingStep=0`).
- **Fix**: Guard `_subscriptions` reads/writes in `BaseEventBroker` with a `threading.Lock` (`_subscriptions_lock`), snapshot matching subscriptions and atomically remove `one_shot` tokens under the lock, and dispatch `_task_group.start_soon(...)` outside the lock.
- **After fix**:
  - `rewind check --runtime python --detect-races --seeds 200 --no-cache -- tests/test_eventbrokers.py::test_concurrent_subscribe_unsubscribe_publish`: **200/200 passed, 0 failed** (`valid=200`, `200 distinct schedules`, 95% CI failure rate < 1.5%, all 10 previously failing seeds passing).
  - Uninstrumented `pytest tests/test_eventbrokers.py`: green.

</details>

### `jd/tenacity` (fork `uhvesta/tenacity`, 5 PRs)

#### #1 — Fix concurrent statistics race and flaky interleaved coroutine test
- **Branch:** `fix/thread-safe-statistics-and-asyncio-test` -> `main` | **State:** `closed` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

1. **Fix concurrent `.statistics` race & `KeyError: 'idle_for'` across threads and `asyncio` tasks** (`tenacity/__init__.py`, `tenacity/asyncio/__init__.py`)
   - **Root cause**: `BaseRetrying.wraps` and `AsyncRetrying.wraps` stored a single shared `dict` on `wrapped_f.statistics = {}` / `async_wrapped.statistics = {}` and called `stats.clear()` on every invocation, while `BaseRetrying._local` used `threading.local()` (shared across concurrent `asyncio` tasks on the same thread). Concurrent invocations cleared or overwrote each other's `statistics` dict, causing `KeyError: 'idle_for'` in multi-threaded runs and cross-task `attempt_number` corruption in `asyncio`.
   - **Fix**:
     - Replaced the shared `dict` on `wrapped_f.statistics` / `async_wrapped.statistics` with a `contextvars.ContextVar`-backed `MutableMapping` proxy (`_LocalStatistics`) so each thread and `asyncio` task gets a fresh per-invocation `dict` while keeping `wrapped_f.statistics` as a stable object reference for outer `functools.wraps` decorators (preserving `#519` compatibility: `my_call.statistics is my_call.__wrapped__.statistics`).
     - Replaced `BaseRetrying._local = threading.local()` with `_ContextLocal` (backed by `contextvars.ContextVar`) so `Retrying` and `AsyncRetrying` isolate both `statistics` and `iter_state` per thread and per `asyncio` task while remaining picklable.
   - Added regression tests:
     - `tests/test_tenacity.py::TestStatistics::test_concurrent_threads_statistics_isolated`
     - `tests/test_asyncio.py::TestAsyncio::test_concurrent_tasks_statistics_isolated`

2. **Fix flaky `test_attempt_number_is_correct_for_interleaved_coroutines`** (`tests/test_asyncio.py`)
   - **Root cause**: The test sliced `attempts[::2]` and `attempts[1::2]`, assuming strict alternating task wakeups from `await asyncio.sleep(0.00001)`.
   - **Fix**: Assert each coroutine observes independent sequential attempt numbers `[1, 2, 3]` regardless of event-loop scheduling order.

## Rewind & Pytest Verification

### Before Fix
- `tests/test_tenacity.py::TestStatistics::test_concurrent_threads_statistics_isolated`: **30/30 failed** under Rewind (`validRuns: 30`, `decidingStep: 0`, `eventHash: sha256:0bbdfdd36e2a8dc34daab29b3a547016a28cd85b9756dd4973927ae5b9e898ae`)
- `tests/test_asyncio.py::TestAsyncio::test_concurrent_tasks_statistics_isolated`: failed deterministically in pytest (`assert (3, 3, 3) == (2, 2, 2)`)
- `tests/test_asyncio.py::TestAsyncio::test_attempt_number_is_correct_for_interleaved_coroutines`: **21/25 failed** under Rewind (`validRuns: 25`, `decidingRange: [2026, 2026]`, `passingForkStep: 2025`, `eventHash: sha256:91cb13f57643d56f4570bdb9eb4d590fd94f99194ef86d474b365dc782b628c2`)

### After Fix
- `tests/test_tenacity.py::TestStatistics::test_concurrent_threads_statistics_isolated`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
- `tests/test_asyncio.py::TestAsyncio::test_concurrent_tasks_statistics_isolated`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
- `tests/test_asyncio.py::TestAsyncio::test_attempt_number_is_correct_for_interleaved_coroutines`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
- Uninstrumented pytest (`PYTHONPATH=. python -m pytest --ignore=tests/test_tornado.py -q`, `tornado` not installed in env): **181 passed, 1 skipped, 15 subtests passed**

</details>

#### #2 — Isolate per-invocation retry statistics across threads and asyncio tasks
- **Branch:** `fix/context-safe-retry-statistics` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fix concurrent `.statistics` race and `KeyError: 'idle_for'` across threads and `asyncio` tasks (`tenacity/__init__.py`, `tenacity/asyncio/__init__.py`).

- **Root cause**: `BaseRetrying.wraps` and `AsyncRetrying.wraps` stored a single shared `dict` on `wrapped_f.statistics = {}` / `async_wrapped.statistics = {}` and called `stats.clear()` on every invocation, while `BaseRetrying._local` used `threading.local()` (shared across concurrent `asyncio` tasks on the same thread). Concurrent invocations cleared or overwrote each other's `statistics` dict, causing `KeyError: 'idle_for'` in multi-threaded runs and cross-task `attempt_number` corruption in `asyncio`.
- **Fix**:
  - Replaced the shared `dict` on `wrapped_f.statistics` / `async_wrapped.statistics` with a `contextvars.ContextVar`-backed `MutableMapping` proxy (`_LocalStatistics`) so each thread and `asyncio` task gets a fresh per-invocation `dict` while keeping `wrapped_f.statistics` as a stable object reference for outer `functools.wraps` decorators (preserving `#519` compatibility: `my_call.statistics is my_call.__wrapped__.statistics`).
  - Replaced `BaseRetrying._local = threading.local()` with `_ContextLocal` (backed by `contextvars.ContextVar`) so `Retrying` and `AsyncRetrying` isolate both `statistics` and `iter_state` per thread and per `asyncio` task while remaining picklable.
- **Tests**:
  - `tests/test_tenacity.py::TestStatistics::test_concurrent_threads_statistics_isolated`
  - `tests/test_asyncio.py::TestAsyncio::test_concurrent_tasks_statistics_isolated`

## Rewind & Pytest Verification

- **Before fix**:
  - `tests/test_tenacity.py::TestStatistics::test_concurrent_threads_statistics_isolated`: **30/30 failed** under Rewind (`validRuns: 30`, `decidingStep: 0`, `eventHash: sha256:0bbdfdd36e2a8dc34daab29b3a547016a28cd85b9756dd4973927ae5b9e898ae`)
  - `tests/test_asyncio.py::TestAsyncio::test_concurrent_tasks_statistics_isolated`: failed deterministically in pytest (`assert (3, 3, 3) == (2, 2, 2)`)
- **After fix**:
  - `tests/test_tenacity.py::TestStatistics::test_concurrent_threads_statistics_isolated`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
  - `tests/test_asyncio.py::TestAsyncio::test_concurrent_tasks_statistics_isolated`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
  - Uninstrumented pytest (`PYTHONPATH=. python -m pytest --ignore=tests/test_tornado.py -q`, `tornado` not installed in env): **181 passed, 1 skipped, 15 subtests passed**

</details>

#### #3 — Fix flaky attempt-number assertion for interleaved coroutines
- **Branch:** `fix/interleaved-coroutines-test-flake` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fix flaky `TestAsyncio.test_attempt_number_is_correct_for_interleaved_coroutines` (`tests/test_asyncio.py`).

- **Root cause**: The test sliced `attempts[::2]` and `attempts[1::2]`, assuming strict alternating task wakeups from `await asyncio.sleep(0.00001)` rather than verifying per-coroutine attempt numbers.
- **Fix**: Group logged attempts by coroutine target (`thing1` / `thing2`) and assert each observes `[1, 2, 3]` regardless of event-loop scheduling order.

## Rewind & Pytest Verification

- **Before fix**:
  - `tests/test_asyncio.py::TestAsyncio::test_attempt_number_is_correct_for_interleaved_coroutines`: **21/25 failed** under Rewind (`validRuns: 25`, `decidingRange: [2026, 2026]`, `passingForkStep: 2025`, `eventHash: sha256:91cb13f57643d56f4570bdb9eb4d590fd94f99194ef86d474b365dc782b628c2`)
- **After fix**:
  - `tests/test_asyncio.py::TestAsyncio::test_attempt_number_is_correct_for_interleaved_coroutines`: **0/200 failed** (`passed: 200`, `validRuns: 200`, `targetPass: 200`, Rewind `--seeds 200 --jobs 2`)
  - Uninstrumented pytest (`PYTHONPATH=. python -m pytest --ignore=tests/test_tornado.py -q`, `tornado` not installed in env): **179 passed, 1 skipped, 15 subtests passed**

</details>

#### #4 — Use monotonic clock in test current_time_ms() helper
- **Branch:** `fix/monotonic-current-time-ms` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fix wall-clock timing flakiness in `current_time_ms()` (`tests/test_tenacity.py`) used by elapsed-time test assertions (`TestDecoratorWrapper.test_with_wait`, `TestRetryWith.test_redefine_wait`, and `tests/test_asyncio.py::TestContextManager::test_sleeps`).

- **Root cause**: `current_time_ms()` called `time.time()` instead of `time.monotonic()`. Because `time.time()` tracks wall-clock time, backward or forward clock adjustments (NTP/DST/clock skew) cause elapsed-time measurements `current_time_ms() - start` to go negative (`-99 >= 250`, `-564 >= 500`) or jump forward (`2523 < 1.1`). Note that `RetryCallState` in `tenacity` already uses `time.monotonic()`.
- **Fix**: Switch `current_time_ms()` from `round(time.time() * 1000)` to `round(time.monotonic() * 1000)`.

## Rewind & Pytest Verification

- **Before fix** (`--clock-chaos --clock-epoch midnight --seeds 50` on the three affected tests):
  - `24/50` failed (`targetPass: 26`, `targetFailure: 24`, `validRuns: 50`, first failure `ceb47342fcc687f6`, `eventHash: sha256:99e6927f08d199f4231ea870528428d81369c8b0fbe19781701a82c266f25bac`)
  - `TestDecoratorWrapper::test_with_wait`: `AssertionError: -99 not greater than or equal to 250` (run `bfcc340e3734bf3c`)
  - `TestRetryWith::test_redefine_wait`: `AssertionError: assert -564 >= 500` (run `243fb185756d8912`)
  - `TestContextManager::test_sleeps`: `AssertionError: 1047 not less than 1.1` (run `ceb47342fcc687f6`)
- **After fix** (`--clock-chaos --clock-epoch midnight --seeds 200 --no-cache`):
  - `0/200` failed (`passed: 200`, `validRuns: 200`, `targetPass: 200`, `distinctSchedules: 200`, `confidenceBound95: 0.0149`, including all 24 prior failing seeds re-run and passing)
- **Uninstrumented pytest** (`.venv/bin/pytest -q`): `185 passed, 15 subtests passed`

</details>

#### #5 — Isolate per-iteration state in AsyncRetrying.__aiter__
- **Branch:** `fix/async-retrying-aiter-isolation` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

Fix shared mutable iteration state in `AsyncRetrying.__aiter__` / `__anext__` (`tenacity/asyncio/__init__.py`) so concurrent `asyncio` tasks and nested `async for` loops sharing an `AsyncRetrying` instance do not corrupt each other's `RetryCallState`.

- **Root cause**: Unlike `BaseRetrying.__iter__`, which is a generator function keeping `retry_state` local to each iteration frame, `AsyncRetrying.__aiter__` returned `self` and stored `self._retry_state` and `self._disabled_iter_done` directly on the `AsyncRetrying` instance. Concurrent `async for attempt in retrying:` tasks (or nested `async for` loops) overwrote `self._retry_state` and `self._disabled_iter_done`, causing tasks to inspect/mutate another task's `RetryCallState`—silently dropping raised exceptions without retrying, running extra attempts when `enabled=False`, and corrupting `attempt_number`.
- **Fix**: Convert `AsyncRetrying.__aiter__` into an `async def` generator returning `t.AsyncGenerator[AttemptManager, None]` (mirroring `BaseRetrying.__iter__`) so every `async for` loop owns its own isolated `retry_state`, and remove the shared `_retry_state` / `_disabled_iter_done` instance attributes and `__anext__`.
- **Tests** (`tests/test_asyncio.py`):
  - `TestAsyncEnabled.test_enabled_false_aiter_concurrent_tasks_isolated`
  - `TestContextManager.test_aiter_concurrent_tasks_isolated`
  - `TestContextManager.test_aiter_nested_loops_isolated`

## Rewind & Pytest Verification

- **Before fix**:
  - Uninstrumented pytest: all 3 new tests failed (`ValueError` silently swallowed as `None` in `test_enabled_false_aiter_concurrent_tasks_isolated`; `attempts_by_task["failing"] == [1, 1, 3]` instead of `[1, 2, 3]` in `test_aiter_concurrent_tasks_isolated`; `Failed: DID NOT RAISE ValueError` in `test_aiter_nested_loops_isolated`)
  - Rewind (`--detect-races --detect-check-then-act --seeds 30`): `30/30` failed (`validRuns: 30`, `targetFailure: 30`, first failure `af739d7afc7bda03`, `eventHash: sha256:5e2b0ddac40b83545dd8a11492fa6a9e2e84d3338ba166f6f29c752b03cb107a`)
- **After fix**:
  - Rewind (`--detect-races --detect-check-then-act --seeds 200 --no-cache`): `0/200` failed (`passed: 200`, `validRuns: 200`, `targetPass: 200`, `distinctSchedules: 200`, `confidenceBound95: 0.0149`, including all 30 prior failing seeds re-run and passing)
  - Uninstrumented pytest (`.venv/bin/pytest -q`): `188 passed, 15 subtests passed`

</details>

### `urllib3/urllib3` (fork `uhvesta/urllib3`, 5 PRs)

#### #1 — Fix HTTPConnectionPool concurrent close() connection leak and NoneType AttributeErrors
- **Branch:** `fix/rewind-connectionpool-close-races` -> `main` | **State:** `open` | **Date:** 2026-12-11

<details>
<summary>Full PR description & root cause</summary>

## Summary

Three genuine production concurrency bugs discovered and confirmed in `HTTPConnectionPool` (`src/urllib3/connectionpool.py`) using Rewind (`rewind check --all-deterministic`, `rewind where`, and `rewind confirm`):

1. **Connection leak on concurrent `_put_conn()` + `close()`**
   - `_put_conn()` loaded `self.pool` (`old_pool`) before `close()` set `self.pool = None` and drained `old_pool`, then inserted `conn` into the orphaned queue without closing it.
   - **Fix**: Capture local `pool = self.pool`, put `conn` into `pool`, and re-check `if self.pool is None: _close_pool_connections(pool)`.
2. **`AttributeError: 'NoneType' object has no attribute 'qsize'` on concurrent full non-blocking `_put_conn()` + `close()`**
   - In `except queue.Full:`, `log.warning(..., self.pool.qsize())` dereferenced `self.pool` after `close()` set it to `None` (and fell through to close `conn` twice).
   - **Fix**: Log `pool.qsize()` on the local reference and `return`.
3. **`AttributeError: 'NoneType' object has no attribute 'get'` on concurrent `pool.close()`**
   - TOCTOU between `if self.pool is None:` and `old_pool, self.pool = self.pool, None` allowed two threads to race into `_close_pool_connections(None)`.
   - **Fix**: Guard `if old_pool is not None:` before `_close_pool_connections(old_pool)`.

## Verification
- `rewind confirm`: `[confirmed] data_race:HTTPConnectionPool:1.pool` on all 3 races pre-fix
- `rewind check --all-deterministic --seeds 200`: `200/200` passed on all 3 new concurrency regression tests (replaying all previously failing seeds first; 95% CI < 1.5%)
- Uninstrumented pytest: `427 passed, 0 failed` across `test_connectionpool.py`, `test_poolmanager.py`, `test_queue_monkeypatch.py`, and `test/with_dummyserver/test_connectionpool.py`

</details>

#### #2 — Fix RecentlyUsedContainer.pop() and setdefault() concurrency races
- **Branch:** `fix/recently-used-container-pop-setdefault-races` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

`RecentlyUsedContainer` (`src/urllib3/_collections.py`) inherits `pop()` and `setdefault()` unguarded from `collections.abc.MutableMapping`, performing separate lock acquisitions for lookup (`self[key]`) and mutation (`del self[key]` / `self[key] = default`).

Under concurrent access, this causes two genuine TOCTOU check-then-act races:
1. **`pop()` race**:
   - Two threads concurrently calling `d.pop(key, None)` can both observe the key via `self[key]`, with the second thread crashing with `KeyError` in `__delitem__` despite a default being supplied.
   - Concurrent `d.pop(key)` and `d[key] = new_value` can interleave between `self[key]` and `del self[key]`, causing `pop()` to delete and dispose `new_value` while returning the already-disposed `old_value`.
2. **`setdefault()` race**:
   - Two threads concurrently calling `d.setdefault(key, v1)` and `d.setdefault(key, v2)` can both miss on `self[key]` and overwrite each other, disposing `v1` while returning `v1` to the first caller instead of the surviving entry in the container.

## Fix
- Override `RecentlyUsedContainer.pop()` and `RecentlyUsedContainer.setdefault()` to perform lookup and mutation atomically under `self.lock`, calling `self.dispose_func` after releasing `self.lock` (matching `__setitem__`, `__delitem__`, and `clear`).
- Add regression tests in `test/test_collections.py`.

## Verification
- **Baseline (Rewind `--all-deterministic --seeds 50`)**:
  - `test_concurrent_pop_with_default`: `6/50` failed (`KeyError` at `src/urllib3/_collections.py:128`)
  - `test_concurrent_pop_and_setitem`: `9/50` failed (e.g. run `4b653a09e43ef20c-2`, deciding step 36 at `src/urllib3/_collections.py:103`)
  - `test_concurrent_setdefault`: `3/50` failed (check-then-act at `src/urllib3/_collections.py:109`)
- **Post-fix (Rewind `--all-deterministic --seeds 200 --jobs 2`)**:
  - `re-ran 8 previously failing (seed, strategy) pair(s) first: 0 failed`
  - `200 schedules (200 distinct, python): 200 passed, 0 failed` (valid runs = 200, 95% CI < 1.5%)
- **Uninstrumented pytest**:
  - `1127 passed, 56 skipped` across `test_collections.py`, `test_poolmanager.py`, `test_connectionpool.py`, `test_retry.py`, `test_util.py`, `test_response.py`, `test_queue_monkeypatch.py`, and `test_http2_probe.py`

</details>

#### #3 — Fix data race and lock leak in _HTTP2ProbeCache
- **Branch:** `fix/http2-probe-cache-races` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

`_HTTP2ProbeCache` (`src/urllib3/http2/probe.py`) accessed `_cache_values` and `_cache_locks` inconsistently across `self._lock` and per-origin `key_lock` (and wrote `self._cache_values[key]` without either lock in `set_and_release`):
1. **Data race on `_cache_values` and `_cache_locks`**:
   - `acquire_and_get()` read/inserted into `_cache_values` under `self._lock` (lines 25, 31), then read `self._cache_locks[key]` and `self._cache_values[key]` outside `self._lock` (lines 36, 41).
   - `set_and_release()` read `_cache_locks[key]` and `_cache_values[key]` without `self._lock` (lines 60, 62), and wrote `self._cache_values[key] = supports_http2` outside both `self._lock` and `with key_lock:` (line 67) while other threads could read or mutate `_cache_values` under `self._lock`.
2. **Lock leak on `ValueError` in `set_and_release()`**:
   - Raising `ValueError` when attempting to reset an already-known origin skipped `key_lock.release()` at the end of `set_and_release()`.

## Fix
- Protect all reads and writes of `self._cache_locks` and `self._cache_values` in `acquire_and_get()` and `set_and_release()` with `self._lock` while preserving the strict `key_lock -> self._lock` lock order (never acquiring `key_lock` while holding `self._lock`).
- Wrap `set_and_release()` in `try ... finally: key_lock.release()` so the caller's probe lock is always released even if `ValueError` is raised.
- Add concurrent and error-path tests in `test/test_http2_probe.py`.

## Verification
- **Baseline**:
  - `rewind confirm 462125e9b15a3c3b`: `[confirmed] data_race:dict:1[('a.example', 443)]:T1@src/urllib3/http2/probe.py:67|T2@src/urllib3/http2/probe.py:25` (and `diag.data_race` at `probe.py:67` vs `probe.py:25`)
- **Post-fix**:
  - `rewind confirm 31c42d4b6e05eec3`: `0 candidate(s) (0 confirmed, 0 benign, 0 total attempts)` and zero `data_race`/`lock_cycle`/`check_then_act` diagnostics
  - `rewind check --all-deterministic --seeds 200 --jobs 2 -- test/test_http2_probe.py`: `200 schedules (200 distinct, python): 200 passed, 0 failed` (valid runs = 200, 95% CI < 1.5%)
- **Uninstrumented pytest**:
  - `554 passed` across `test_http2_probe.py`, `test_http2_connection.py`, `test_connection.py`, `test_connectionpool.py`, `test_poolmanager.py`, and `test_collections.py`

</details>

#### #4 — Fix data race and lost updates on HTTPConnectionPool counters
- **Branch:** `fix/connectionpool-counter-races` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary

`HTTPConnectionPool` (`src/urllib3/connectionpool.py`) performs unsynchronized read-modify-write increments on `self.num_connections` (in `HTTPConnectionPool._new_conn` and `HTTPSConnectionPool._new_conn`) and `self.num_requests` (in `HTTPConnectionPool._make_request`). Under concurrent requests on a pool, increments can be lost (and flagged as data races under free-threading / Rewind `--detect-races`).

Note: This is independent of PR #1 (`close()` / `_put_conn()` `self.pool` races) and does not modify `_put_conn()` or `close()`.

## Fix
- Add `self._stats_lock = threading.Lock()` in `HTTPConnectionPool.__init__`.
- Guard `self.num_connections += 1` (capturing the incremented count for `log.debug`) in `HTTPConnectionPool._new_conn` and `HTTPSConnectionPool._new_conn`, and guard `self.num_requests += 1` in `HTTPConnectionPool._make_request`.
- Add parameterized concurrent regression test `test_concurrent_counter_increments` in `test/test_connectionpool.py` covering both `HTTPConnectionPool` and `HTTPSConnectionPool`.

## Verification
- **Baseline**:
  - `rewind confirm ad4f9c78ab2e6437`:
    - `[confirmed] data_race:FakePool:1.num_connections:T1@src/urllib3/connectionpool.py:246|T3@src/urllib3/connectionpool.py:246` -> `failing_run_id=c0309ecbcdaf2fe9` (`AssertionError: assert 2 == 3`)
    - `[confirmed] data_race:FakePool:1.num_requests:T2@src/urllib3/connectionpool.py:461|T3@src/urllib3/connectionpool.py:461` -> `failing_run_id=5bd8e42df253799f` (`AssertionError: assert 2 == 3`)
- **Post-fix**:
  - Zero `diag.data_race` events in `events.jsonl` (`8d08b2b3fe019fec`)
  - `rewind check --all-deterministic --seeds 200 --jobs 2 -- test/test_connectionpool.py::TestConnectionPool::test_concurrent_counter_increments`: `200 schedules (200 distinct, python): 200 passed, 0 failed` (valid runs = 200, 95% CI < 1.5%)
- **Uninstrumented pytest**:
  - `240 passed` across `test_connectionpool.py`, `test_poolmanager.py`, `test_queue_monkeypatch.py`, and `test_collections.py`

</details>

#### #5 — Fix deadlock when HTTPConnectionPool.close() is called while threads block in _get_conn()
- **Branch:** `fix/get-conn-close-deadlock` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Root Cause

In `HTTPConnectionPool`, when `block=True` and all pooled connections are checked out, threads calling `_get_conn(timeout=None)` block indefinitely inside `pool.get(block=True, timeout=None)`.

When another thread concurrently calls `pool.close()`, `close()` swaps `old_pool, self.pool = self.pool, None` and drains `old_pool`, but never wakes threads already blocked in `old_pool.get(block=True)`. Subsequent `_put_conn()` calls observe `self.pool is None` and close connections instead of returning them to `old_pool`, leaving all blocked `_get_conn()` waiters deadlocked forever instead of raising `ClosedPoolError`.

## Fix

- Track active blocking `_get_conn()` waiters under a lightweight `threading.Lock` (`_close_lock`) and a module-level `_CLOSED_POOL_SENTINEL`.
- In `close()`, atomically set `self.pool = None` under `_close_lock`, drain and close pooled connections, and if any blocking waiters are registered, put `_CLOSED_POOL_SENTINEL` into `old_pool` to wake them.
- In `_get_conn()`, woken waiters relay `_CLOSED_POOL_SENTINEL` while other waiters remain, close any connection received concurrently after close, drain any remaining sentinel when the last waiter exits (preserving the existing invariant that `old_pool.get(block=False)` raises `queue.Empty` after `close()`), and raise `ClosedPoolError`.

## Reproduction & Verification (Rewind)

- **Before fix**: `rewind check --runtime python --seeds 20 -- test/test_connectionpool.py::TestConnectionPool::test_blocking_get_conn_unblocks_on_close` failed **14/20** schedules with waiter deadlock (run `8672aab31c415b69`, `decidingStep=7`, top ordering predicate `src/urllib3/connectionpool.py:1222 before src/urllib3/connectionpool.py:276`, score `-1.000`).
- **After fix**:
  - `rewind check --runtime python --seeds 205 --no-cache -- test/test_connectionpool.py::TestConnectionPool::test_blocking_get_conn_unblocks_on_close`: **201 passed, 0 failed** (`valid=201`, `201 distinct schedules`, 95% CI failure rate < 1.5%; 4 unrelated startup CPU-stall instrumentation aborts during `brotli` import excluded from `validRuns`; across three verification batches 598/598 valid schedules passed with 0 failures).
  - Uninstrumented `pytest test/test_connectionpool.py test/test_queue_monkeypatch.py`: **146 passed** (0 failed).

</details>

### `jodal/pykka` (fork `uhvesta/pykka`, 4 PRs)

#### #1 — Fix teardown race in test_threading_actor fixtures
- **Branch:** `fix/threading-actor-fixture-teardown-race` -> `main` | **State:** `open` | **Date:** 2026-12-07

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a thread-teardown race condition in `tests/test_threading_actor.py` where `test_actor_thread_is_not_daemonic_by_default` can fail intermittently with `assert len(actor_threads) == 1` (`2 == 1`).

## Root Cause
1. In `src/pykka/_actor.py` (`_actor_loop_running`), `envelope.reply_to.set(response)` resolves the `stop()` reply `Future` **before** `_actor_loop_teardown()` completes and before the actor's OS thread exits.
2. In `tests/test_threading_actor.py`, `regular_actor_ref` and `daemon_actor_ref` fixture teardowns call `ref.stop()` without waiting for the actor thread to terminate.
3. When `test_actor_thread_is_not_daemonic_by_default` runs right after `test_actor_thread_is_named_after_pykka_actor_class`, the previous test's `RegularActor-0` thread can still be alive in `threading.enumerate()` alongside `RegularActor-1`, causing `assert len(actor_threads) == 1` to fail.

## Fix
Track the actor thread(s) spawned by `regular_actor_ref` and `daemon_actor_ref` during fixture setup and `join(timeout=5)` them in fixture teardown after `ref.stop()`.

## Verification
- **Before fix (`rewindpy check --seeds 50 tests/test_threading_actor.py`)**: 26 passed, 24 failed (`decidingStep = 180`, 10/10 identical `rewindpy replay`, passing fork at step 179).
- **After fix (`rewindpy check --seeds 200 tests/test_threading_actor.py`)**: **200 passed, 0 failed**.
- **Uninstrumented `pytest tests/test_threading_actor.py`**: **3 passed**.

</details>

#### #2 — Fix TOCTOU race between ActorRef.ask/tell and actor teardown
- **Branch:** `fix/actor-ref-teardown-toctou` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a TOCTOU race condition between `ActorRef.ask()` / `ActorRef.tell()` (including `ActorRef.stop()`) and `Actor._actor_loop_teardown()` that can cause `ask()` / `stop()` to hang forever (deadlock) or raise `Timeout` instead of `ActorDeadError` / `False`, and `tell()` to enqueue into an abandoned inbox.

## Root Cause
1. `ActorRef.ask()` and `ActorRef.tell()` check `self.is_alive()` (`not self.actor_stopped.is_set()`) and then call `self.actor_inbox.put(...)` with no synchronization against `Actor._actor_loop_teardown()`.
2. If the actor thread handles `_ActorStop`, sets `actor_stopped`, drains `actor_inbox` in `_actor_loop_teardown()`, and exits between the caller's `is_alive()` check and `actor_inbox.put(...)`, the envelope is placed into an inbox that will never be read again.
3. Callers awaiting the reply future (`ask()`, `stop()`) block indefinitely (or raise `Timeout`), and `tell()` silently drops the message instead of raising `ActorDeadError`.

## Fix
- Add `_inbox_lock = threading.Lock()` to `ActorRef` and guard the `is_alive()` + `actor_inbox.put(...)` sequence in `ActorRef.tell()` and `ActorRef.ask()`.
- Guard `Actor._actor_loop_teardown()`'s inbox-draining loop with `self.actor_ref._inbox_lock`. Because `_actor_loop_teardown()` only runs after `self.actor_stopped` is set, any concurrent `ask()`/`tell()` either completes `put()` before `_actor_loop_teardown()` drains the inbox, or observes `not is_alive()` after teardown completes and raises `ActorDeadError`.
- Add regression tests `test_ask_concurrent_with_stop_does_not_hang` and `test_concurrent_stop_does_not_hang` in `tests/test_ref.py`.

## Verification
- **Before fix (`rewind check --preempt-on line --strategy conflict --seeds 50`)**:
  - `test_ask_concurrent_with_stop_does_not_hang` / `test_concurrent_stop_does_not_hang`: **48 passed, 2 failed** (deadlock at step 328, `decidingStep = 282`, passing fork at step 281).
  - Counterfactual proof on standalone repro (`rewind prove --no-warm-pool`): **`PROVEN_CAUSAL`** (`minimalDiffSize = 1`, `commonPrefixSteps = 180`, flipped order on inbox lock between `src/pykka/_actor.py:280` and `src/pykka/_ref.py:168`).
- **After fix**:
  - `rewind check --preempt-on line --strategy conflict --seeds 200` on the two regression tests: **200 passed, 0 failed** (including re-running failing seeds 19 and 1).
  - `rewind check --strategy pct-sync --seeds 200 tests/test_ref.py`: **200 passed, 0 failed**.
  - Uninstrumented `pytest`: **162 passed**.

</details>

#### #3 — Fix ThreadingFuture.get() missing get-hook re-check after wakeup
- **Branch:** `fix/threading-future-get-hook-wakeup` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a race condition in `ThreadingFuture.get()` where a caller blocked in `get()` before `set_get_hook()` is called fails to observe the newly installed hook when woken by `set_get_hook()`'s `notify_all()`, causing `get()` to time out or hang forever.

## Root Cause
1. In `src/pykka/_threading.py`, `ThreadingFuture.set_get_hook()` acquires `self._condition`, installs the hook via `super().set_get_hook(func)`, and calls `self._condition.notify_all()` to wake blocked `get()` waiters.
2. However, `ThreadingFuture.get()` only called `super().get(timeout=timeout)` once *before* entering `while self._result is None:`.
3. When a waiter blocks in `self._condition.wait()` and is woken by `set_get_hook()`, `self._result` remains `None` (and `set()`/`set_exception()` now raise `queue.Full`), so the waiter loops back into `wait()` without ever re-checking `self._get_hook` and raises `Timeout` (or blocks indefinitely when `timeout=None`).

## Fix
- Move the `super().get(timeout=hook_timeout)` check inside the `while self._result is None:` loop in `ThreadingFuture.get()`, updating `hook_timeout = max(0.0, deadline - time.monotonic())` after waiting when a finite `timeout` was given.
- Add regression test `test_get_woken_by_concurrent_set_get_hook` in `tests/test_future.py`.

## Verification
- **Before fix (`rewind check --strategy pct-sync --seeds 30 -- -k test_get_woken_by_concurrent_set_get_hook tests/test_future.py`)**: **13 passed, 17 failed** (`Timeout: 0.5 seconds`, `decidingStep = 8` at `src/pykka/_threading.py:58`, passing fork at step 7).
- **After fix**:
  - `rewind check --strategy pct-sync --seeds 200 -- -k test_get_woken_by_concurrent_set_get_hook tests/test_future.py`: **200 passed, 0 failed** (including re-running all 17 previously failing seeds).
  - `rewind check --strategy pct-sync --seeds 200 tests/test_future.py`: **200 passed, 0 failed**.
  - Uninstrumented `pytest`: **161 passed**.

</details>

#### #4 — Fix cross-test ActorRegistry.stop_all() leak in test_actor
- **Branch:** `fix/test-actor-base-exception-leak` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a cross-test race condition in `tests/test_actor.py` where `test_all_actors_are_stopped_on_base_exception` can cause a later test (`test_actor_processes_all_messages_before_stop_on_self_stops_it`) to fail intermittently with `AssertionError: assert False` (`greetings_was_received.is_set()`).

## Root Cause
1. In `src/pykka/_actor.py` (`_actor_loop_running`), when an actor catches `BaseException`, it executes `self._stop()` (which unregisters `self` from `ActorRegistry` and invokes `on_stop()`, setting `events.on_stop_was_called`) **before** calling `ActorRegistry.stop_all()`.
2. `tests/test_actor.py::test_all_actors_are_stopped_on_base_exception` only started a single actor and returned as soon as `events.on_stop_was_called` was set (and also contained duplicated assertion lines 292–294 without testing that other running actors are stopped).
3. As a result, the actor thread from `test_all_actors_are_stopped_on_base_exception` could remain paused before `ActorRegistry.stop_all()`, and then execute `ActorRegistry.stop_all()` after a subsequent test (`test_actor_processes_all_messages_before_stop_on_self_stops_it`) had started and registered its own actor—prematurely stopping it before its queued `"greetings"` message was processed.

## Fix
- Start a second actor (`other_events`) in `test_all_actors_are_stopped_on_base_exception`, verify both actors are registered (`len(ActorRegistry.get_all()) == 2`), wait for both `events.on_stop_was_called` and `other_events.on_stop_was_called`, and assert `len(ActorRegistry.get_all()) == 0`.
- Because `ActorRegistry.stop_all()` evaluates `ActorRegistry.get_all()` once before stopping the second actor, waiting for `other_events.on_stop_was_called` guarantees the crashing actor thread will no longer inspect `ActorRegistry` or stop actors from later tests (and removes the duplicated assertions).

## Verification
- **Before fix**:
  - `rewind check --strategy pct-sync --seeds 30 -- -k "test_all_actors_are_stopped_on_base_exception or test_actor_processes_all_messages_before_stop_on_self_stops_it" tests/test_actor.py`: **24 passed, 6 failed** (`decidingStep = 450`, passing fork at step 449).
  - `rewind check --strategy pct-sync --seeds 50 tests/test_actor.py`: **49 passed, 1 failed** (seed 22, `decidingStep = 6362`, passing fork at step 6361).
- **After fix**:
  - `rewind check --strategy pct-sync --seeds 200 -- -k "test_all_actors_are_stopped_on_base_exception or test_actor_processes_all_messages_before_stop_on_self_stops_it" tests/test_actor.py`: **200 passed, 0 failed** (including all 6 previously failing seeds).
  - `rewind check --strategy pct-sync --seeds 200 tests/test_actor.py`: **200 passed, 0 failed** (including previously failing seed 22).
  - Uninstrumented `pytest`: **160 passed**.

</details>

### `prometheus/client_python` (fork `uhvesta/client_python`, 3 PRs)

#### #1 — Fix RestrictedRegistry.collect() torn-snapshot race and TestPushGateway socket/thread leaks
- **Branch:** `fix/rewind-restricted-registry-race-and-socket-leaks` -> `master` | **State:** `open` | **Date:** 2026-12-11

<details>
<summary>Full PR description & root cause</summary>

## Summary

Two genuine concurrency and resource-leak bugs discovered and formally verified in `prometheus/client_python` using Rewind (`rewind check`, `rewind prove`, and `--detect-port-leaks`):

1. **Production torn-snapshot data race in `RestrictedRegistry.collect()` (`prometheus_client/registry.py:161`)**
   - `collectors = set(self._registry._collectors_without_names)` read `_collectors_without_names` outside `with self._registry._lock:`, while `register()` / `unregister()` mutate it under `self._lock`. A concurrent reader could snapshot an empty set before acquiring `_lock` and observe a torn registry state.
   - **Causal proof**: `rewind prove` → `PROVEN_CAUSAL` (`single_schedule_switch`, `|Δ|=1`, `commonPrefixSteps=20`, `probesExecuted=10`, necessity & sufficiency proven) → after fix, `rewind prove --verify` → `FIXED`.
   - **Fix**: Moved `collectors = set(self._registry._collectors_without_names)` inside `with self._registry._lock:`. Added regression test `TestCollectorRegistry.test_restricted_registry_concurrent_unnamed_register_unregister`.
2. **48 leaked listening sockets & 22+ zombie daemon threads in `TestPushGateway` (`tests/test_exposition.py`)**
   - `TestPushGateway.setUp()` started two `HTTPServer`s and two daemon threads per test method (24 tests) with no `tearDown()` or `server_close()`, leaving unused redirect server threads blocked in `select()` indefinitely.
   - **Fix**: Use `serve_forever(poll_interval=0.05)` and add `tearDown()` calling `shutdown()`, `server_close()`, and `join()`.

## Verification
- `rewind prove --verify`: `FIXED`
- `rewind check --all-deterministic --seeds 200`: `200/200` passed on `test_restricted_registry_concurrent_unnamed_register_unregister` (95% CI < 1.5%)
- `rewind check --detect-port-leaks --seeds 200`: `200/200` passed on `TestPushGateway::test_push` and `10/10` on full `TestPushGateway` (0 leaked ports)
- Uninstrumented pytest: `322 passed, 1 skipped, 32 subtests passed`

</details>

#### #2 — Synchronize Summary and Histogram observe/collect snapshots
- **Branch:** `fix/histogram-summary-torn-snapshot` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes torn-snapshot concurrency races in `Summary` and `Histogram` (`prometheus_client/metrics.py`) where concurrent `observe()` and `collect()` calls could expose inconsistent `_count`/`_sum`/`_bucket` values.

## Root Cause
- `Summary.observe()` updated `self._count` and `self._sum` under separate `ValueClass` locks while `Summary._child_samples()` read them separately, allowing `collect()` to observe an incremented `_count` paired with a stale `_sum` (e.g., `_count == 1.0`, `_sum == 0.0`).
- `Histogram.observe()` updated `self._sum` before incrementing `self._buckets[i]` without a per-child lock while `Histogram._child_samples()` summed buckets and then read `self._sum`, allowing `collect()` to observe `_sum` ahead of `_bucket`/`_count` or torn bucket totals.

## Fix
Add a per-child `self._lock = Lock()` in `Summary._metric_init()` and `Histogram._metric_init()` (matching `Info` and `Enum`), synchronizing `observe()` and `_child_samples()`. Added `test_concurrent_observe_and_collect_consistent` for both `TestSummary` and `TestHistogram`.

## Verification (Rewind)
- **Before**:
  - `TestSummary`: `rewind py check --venv .venv --seeds 50 --jobs 2 -- tests/test_core.py -k "TestSummary and test_concurrent_observe_and_collect_consistent"` -> **48/50 failed** (first failure: `seed 2`, run `c6dba50ec88691b3`, `decidingStep: 116`, `AssertionError: 10.0 != 0.0`).
  - `TestHistogram`: `rewind py check --venv .venv --seeds 50 --jobs 2 -- tests/test_core.py -k "TestHistogram and test_concurrent_observe_and_collect_consistent"` -> **49/50 failed** (first failure: `seed 0`, run `d4b89559360a00fb`, `AssertionError: 10.0 != 2.0`).
- **After**: `rewind py check --venv .venv --seeds 200 --jobs 2 -- tests/test_core.py -k test_concurrent_observe_and_collect_consistent` -> **200/200 passed, 0 failed** (re-ran all 48 previously failing schedules; 95% CI failure rate < 1.5%).
- **Uninstrumented**: `pytest` -> **492 passed, 16 skipped**.

</details>

#### #3 — Synchronize Counter inc/reset/collect and clear exemplar on reset
- **Branch:** `fix/counter-reset-exemplar-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes concurrency races and stale exemplar retention in `Counter` (`prometheus_client/metrics.py`) across `inc(exemplar=...)`, `reset()`, and `collect()`.

## Root Cause
- `Counter.inc(amount, exemplar=...)` updated `self._value.inc(amount)` and `self._value.set_exemplar(...)` under separate locks while `_child_samples()` read `self._value.get()`, `self._value.get_exemplar()`, and `self._created` independently, allowing `collect()` to observe a new `_total` paired with a stale or missing exemplar.
- `Counter.reset()` updated `self._value.set(0)` and `self._created = time.time()` without locking and without clearing the exemplar (`self._value.set_exemplar(None)`), allowing `collect()` to observe `_total == 0` with a pre-reset `_created` timestamp or stale exemplar.

## Fix
Add a per-child `self._lock = Lock()` in `Counter._metric_init()`, synchronize `inc()`, `reset()`, and `_child_samples()` under `self._lock`, and clear the exemplar via `self._value.set_exemplar(None)` in `reset()`. Added `test_concurrent_inc_exemplar_and_collect_consistent` and `test_concurrent_reset_and_collect_consistent` in `tests/test_core.py`.

## Verification (Rewind)
- **Before**:
  - `test_concurrent_inc_exemplar_and_collect_consistent`: **35/50 failed** (first failure: `seed 0`, run `a4c2123cb4e9ba58`, `decidingStep: 324`, `AssertionError: '3' != '2'`).
  - `test_concurrent_reset_and_collect_consistent`: **50/50 failed** (first failure: `seed 0`, run `c4ad70dd0b451ece`, stale `Exemplar` retained after `reset()`).
- **After**:
  - `rewind py check --venv .venv --seeds 200 --jobs 2 -- tests/test_core.py -k test_concurrent_inc_exemplar_and_collect_consistent` -> **200/200 passed, 0 failed** (95% CI failure rate < 1.5%).
  - `rewind py check --venv .venv --seeds 200 --jobs 2 -- tests/test_core.py -k test_concurrent_reset_and_collect_consistent` -> **200/200 passed, 0 failed** (95% CI failure rate < 1.5%).
- **Uninstrumented**: `pytest` -> **492 passed, 16 skipped**.

</details>

### `grantjenks/python-diskcache` (fork `uhvesta/python-diskcache`, 3 PRs)

#### #1 — Use monotonic clock for elapsed duration in memoize_stampede and its test
- **Branch:** `fix/memoize-stampede-monotonic` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Replaces wall-clock `time.time()` with `time.monotonic()` for elapsed-duration measurement in `memoize_stampede` (`diskcache/recipes.py`) and `test_memoize_stampede` (`tests/test_recipes.py`).

## Root Cause
- `memoize_stampede`'s internal `timer()` computed `delta = time.time() - start`. A backward wall-clock jump (e.g., NTP step) during `func(*args, **kwargs)` produces a negative `delta`, corrupting the XFetch early-recomputation check (`-delta * beta * math.log(random.random()) < ttl`) and passing a negative `expire=delta` to `cache.add(...)`.
- `test_memoize_stampede` used `while (time.time() - start) < 1:` for a 1-second loop, causing spurious `AssertionError: assert 0 > 0` on forward wall-clock jumps and extended loops on backward jumps.

## Fix
Use `time.monotonic()` in `memoize_stampede`'s `timer()` and `test_memoize_stampede`, and add `test_memoize_stampede_clock_jump` verifying `delta >= 0` across backward wall-clock jumps.

## Verification (Rewind)
- **Before**: `rewind py check --venv .venv --seeds 20 --jobs 2 --strategy pct --clock-chaos --seed-entropy -- tests/test_recipes.py -k test_memoize_stampede` -> **12/20 failed** (first failure: `seed 1`, run `746b594b597099b4`, `decidingStep: 1`; `rewind where fe37c9b1f3ebd082 --step 3` showed `CLOCK_JUMP wall.chaos` at `tests/test_recipes.py:103-104`).
- **After**: `rewind py check --venv .venv --seeds 200 --jobs 2 --strategy pct --clock-chaos --seed-entropy -- tests/test_recipes.py -k test_memoize_stampede` -> **200/200 passed, 0 failed** (95% CI failure rate < 1.5%).
- **Uninstrumented**: `pytest -q -o addopts="" tests/test_recipes.py` -> **6 passed**.

</details>

#### #2 — Synchronize FanoutCache sub-cache creation and close sub-caches on close()
- **Branch:** `fix/fanout-subcache-lock-and-close` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a check-then-insert race in `FanoutCache.cache()`, `FanoutCache.deque()`, and `FanoutCache.index()`, and fixes SQLite connection leaks in `FanoutCache.close()` (`diskcache/fanout.py`).

## Root Cause
1. `FanoutCache.cache()`, `deque()`, and `index()` performed unsynchronized check-then-insert on `self._caches`, `self._deques`, and `self._indexes`. Concurrent threads requesting the same sub-cache name both miss on `KeyError`, construct distinct `Cache`/`Deque`/`Index` instances over the same directory, violate returned instance identity (`c1 is c2`), and leak the overwritten instance's open `sqlite3.Connection`.
2. `FanoutCache.close()` cleared `self._caches`, `self._deques`, and `self._indexes` without calling `.close()` on stored sub-cache/deque/index `Cache` instances, leaking open SQLite connections.

## Fix
Guard `self._caches`, `self._deques`, and `self._indexes` with a per-instance `threading.RLock()` (`self._lock`, recreated via `__init__` in `__setstate__` for pickle compatibility), and close all stored sub-caches, deque caches, and index caches under `self._lock` in `FanoutCache.close()`. Added `test_cache_deque_index_concurrent` and `test_close_subcaches`.

## Verification (Rewind)
- **Before**: `rewind py check --venv .venv --seeds 20 --jobs 2 --strategy pct -- tests/test_fanout.py -k "test_cache_deque_index_concurrent or test_close_subcaches"` -> **20/20 failed** (first failure: `seed 0`, run `a5d97bce10ec07df`; distinct `Cache` objects created concurrently and leaked connections after `close()`).
- **After**: `rewind py check --venv .venv --seeds 200 --jobs 2 --strategy pct -- tests/test_fanout.py -k "test_cache_deque_index_concurrent or test_close_subcaches"` -> **200/200 passed, 0 failed** (95% CI failure rate < 1.5%).
- **Uninstrumented**: `pytest -q -o addopts="" tests/test_fanout.py` -> **44 passed**.

</details>

#### #3 — Use monotonic clock for SQLite lock-retry deadlines in Cache
- **Branch:** `fix/core-monotonic-retry-deadline` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Replaces wall-clock `time.time()` with `time.monotonic()` for the 60-second `sqlite3.OperationalError('database is locked')` retry loops in `Cache._sql_retry` and `Cache.reset` (`diskcache/core.py`).

## Root Cause
Both `_sql_retry` (`diskcache/core.py:663-674`) and `Cache.reset` (`diskcache/core.py:2430-2449`) tracked retry elapsed time with `start = time.time()` and `diff = time.time() - start; if diff > 60: raise`. A forward wall-clock jump (NTP/DST/VM resume) > 60s immediately aborts the retry loop on the first lock contention error, while a backward jump extends retries past 60s.

## Fix
Switch `start` and `diff` in `_sql_retry` and `Cache.reset` from `time.time()` to `time.monotonic()`. Added `test_sql_retry_clock_jump` and `test_reset_pragma_clock_jump`.

## Verification (Rewind)
- **Before**: `rewind py check --venv .venv --seeds 20 --jobs 2 --strategy pct --clock-chaos -- tests/test_core.py -k "test_sql_retry_clock_jump or test_reset_pragma_clock_jump"` -> **20/20 failed** (first failure: `seed 0`, run `5df997ba0c551803`; `sqlite3.OperationalError: database is locked` immediately after wall-clock jump).
- **After**: `rewind py check --venv .venv --seeds 200 --jobs 2 --strategy pct --clock-chaos -- tests/test_core.py -k "test_sql_retry_clock_jump or test_reset_pragma_clock_jump"` -> **200/200 passed, 0 failed** (95% CI failure rate < 1.5%).
- **Uninstrumented**: `pytest -q -o addopts="" tests/test_core.py` -> **89 passed**.

</details>

### `gorakhargosh/watchdog` (fork `uhvesta/watchdog`, 3 PRs)

#### #1 — Fix DelayedQueue.close() race, multi-consumer deadlock, and post-close delayed get()
- **Branch:** `fix/delayed-queue-close-race` -> `master` | **State:** `open` | **Date:** 2026-12-10

<details>
<summary>Full PR description & root cause</summary>

Reproduced deterministically with Rewind (`rewind check --all-deterministic --seeds 200`: 200/200 failed on multi-consumer `close()` and post-`close()` delayed `get()`).

### Root Causes Fixed
1. `DelayedQueue.close()` mutated `self._closed = True` outside `self._not_empty` lock and called `notify()` instead of `notify_all()`, leaving additional waiting consumers deadlocked.
2. `DelayedQueue.get()` did not re-check `self._closed` after sleeping for `time_left`, returning an item instead of `None` after `close()`.
3. `DelayedQueue.get()` checked `self._queue[0][0] is head` instead of entry identity, returning re-queued items before their new delay elapsed.

### Verification
- `rewind check --all-deterministic --seeds 200` on all 5 `test_delayed_queue` targets: 200/200 passed
- Uninstrumented `pytest -q tests/test_delayed_queue.py`: 12/12 passed

</details>

#### #2 — Fix DirectorySnapshotDiff hard-link move detection depending on listdir order
- **Branch:** `fix/dirsnapshot-hardlink-move-order` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Fix `DirectorySnapshotDiff` failing to detect moves of hard-linked files depending on `os.scandir`/`listdir` entry order.
- Add regression tests in `tests/test_snapshot_diff.py` and `tests/test_observers_polling.py` covering default `os.scandir` ordering and surviving links sorting last.

## Root Cause
`DirectorySnapshot._inode_to_path` stores only a single path per `(st_ino, st_dev)` — whichever hard link `self.walk()` visited last in `listdir` order. `DirectorySnapshotDiff.__init__` previously relied on `ref.path(inode)` and `snapshot.path(inode)` to pair deleted and created paths. When a file had multiple hard links (e.g. `a` and `z`) and `a` was renamed to `m`, if `z` was yielded last in both snapshots, both lookups resolved to `z` (which remained present in both snapshots with the same inode), causing `DirectorySnapshotDiff` to miss the move and report `files_deleted=[a]` and `files_created=[m]` instead.

## Fix
Group `deleted` paths by `get_inode(ref, path)` and `created` paths by `get_inode(snapshot, path)` (respecting `ignore_device`), then match disappeared and newly appeared paths sharing the same inode key when `old_path != new_path` and `is_same_entry(old_path, new_path)` holds. Symlink creation/deletion against an existing target still has no matching deleted/created counterpart and continues to be reported as created/deleted.

## Verification
- **Rewind baseline (`--listdir-shuffle --seeds 50`)**: `18/50` failed (`32` passed, `0` harness/env errors, `50` valid runs) on `tests/test_snapshot_diff.py -k test_hard_link_rename_independent_of_listdir_order`.
- **Rewind post-fix (`--listdir-shuffle --seeds 200`)**: `200/200` passed (`failed=0`, `validRuns=200`) on `tests/test_snapshot_diff.py -k hard_link`.
- **Uninstrumented pytest**: `.venv/bin/pytest tests/test_snapshot_diff.py tests/test_observers_polling.py` -> `101 passed, 2 skipped`.

</details>

#### #3 — Roll back all scheduled emitters when BaseObserver.on_thread_start() fails
- **Branch:** `fix/observer-start-partial-emitter-leak` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
- Fix `BaseObserver.on_thread_start()` leaking already-started emitter threads and leaving stale watches/handlers when a subsequent emitter fails to start.
- Add a regression test in `tests/test_observer.py` covering partial multi-watch startup failure, thread cleanup, watch/handler rollback, and subsequent `observer.start()` retry.

## Root Cause
In `BaseObserver.on_thread_start()`, when multiple watches were scheduled before `observer.start()` and a later emitter's `start()` raised, the `except Exception:` block only called `self._remove_emitter(emitter)` on the failing emitter:
1. Previously started emitters remained alive as orphaned background threads (including under `with observer:` where `__enter__` raises and `__exit__` never runs).
2. Those already-started `Thread` instances remained in `self._emitters`, causing a subsequent `observer.start()` to fail with `RuntimeError: threads can only be started once`.
3. `self._watches` and `self._handlers` were not cleaned up for the failed watch (and `BaseException` was not caught).

## Fix
Snapshot `emitters = list(self._emitters)` in `BaseObserver.on_thread_start()`. On any `BaseException` during `emitter.start()`, clear `_handlers`, `_watches`, and detach all emitters via `_detach_emitters()`, then stop and join all emitters via `_stop_and_join_emitters(emitters)` before re-raising.

## Verification
- **Rewind baseline (`--detect-races --detect-check-then-act --strategy all --seeds 50`)**: `50/50` failed (`0` passed, `0` harness/env errors, `50` valid runs) on `tests/test_observer.py -k test_partial_start_failure`.
- **Rewind post-fix (`--detect-races --detect-check-then-act --strategy all --seeds 200`)**: `200/200` passed (`failed=0`, `validRuns=200`) on `tests/test_observer.py -k 'start_failure or schedule_failure'`.
- **Uninstrumented pytest**: `.venv/bin/pytest tests/test_observer.py tests/test_observers_api.py` (`71 passed`) and `.venv/bin/pytest tests/test_fsevents.py -k startup_failure` (`2 passed`).

</details>

### `python-websockets/websockets` (fork `uhvesta/websockets`, 3 PRs)

#### #1 — Ignore ConnectionClosed when failing connection on sync keepalive timeout
- **Branch:** `fix/sync-keepalive-connection-closed` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes an unhandled `ConnectionClosed` exception in `websockets.sync.connection.Connection.keepalive()` (`src/websockets/sync/connection.py`) when a keepalive ping times out on a dead/silently dropped peer or races with connection closure.

## Root Cause
When `pong_received.wait(self.ping_timeout)` times out, `Connection.keepalive()` runs:
```python
with self.send_context():
    self.protocol.fail(CloseCode.INTERNAL_ERROR, "keepalive ping timeout")
```
`protocol.fail(...)` moves the connection to `CLOSING`, causing `send_context()` to wait up to `close_timeout` for `recv_events_thread` to exit. When the peer drops EOF as well as frames (or when `close()` concurrently transitions state / `send_data()` raises `OSError`), `send_context()` raises `ConnectionClosedError`. Unlike `Connection.close()` and `self.ping()`, this `send_context()` block did not catch `ConnectionClosed`, causing it to escape into `except Exception:` and log `ERROR:websockets.client:keepalive ping failed` with a traceback.

## Fix
Wrap the `send_context()` block inside `try: ... except ConnectionClosed: pass` and add regression test `test_keepalive_times_out_without_eof` in `tests/sync/test_connection.py`.

## Verification (Rewind)
- **Before**: `rewind py check --venv .venv --runner pytest --jobs 2 --seeds 5 -- -k test_keepalive_times_out_without_eof tests/sync/test_connection.py` -> **5/5 failed** (first failure: `seed 0`, run `8386bf585a5de689`; unexpected `ERROR:websockets.client:keepalive ping failed` log with `ConnectionClosedError`).
- **After**: `rewind py check --venv .venv --runner pytest --jobs 2 --seeds 200 -- -k test_keepalive_times_out_without_eof tests/sync/test_connection.py` -> **200/200 passed, 0 failed** (95% CI failure rate < 1.5%).
- **Uninstrumented**: `python -m unittest tests.sync.test_connection tests.sync.test_messages tests.sync.test_server` -> **371 tests OK (skipped=2)**.

</details>

#### #2 — Ignore EOFError when close_socket races with recv_events processing
- **Branch:** `fix/sync-recv-events-eof-on-close` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a concurrency race in `websockets.sync.connection.Connection` (`src/websockets/sync/connection.py`) where `close_socket()` closing `self.recv_messages` concurrently with `recv_events()` causes `EOFError` to escape `process_event()`, logging an `unexpected internal error` and overwriting `connection_exc` with `EOFError`.

## Root Cause
`recv_events()` parses frames under `self.protocol_mutex`, releases `self.protocol_mutex`, and then calls `self.process_event(event)` -> `self.recv_messages.put(event)`. If another thread invokes `close_socket()` in that window, it acquires `self.protocol_mutex` and calls `self.recv_messages.close()`, setting `recv_messages.closed = True`. When `recv_events_thread` subsequently calls `self.recv_messages.put(event)`, `Assembler.put()` raises `EOFError("stream of frames ended")`, which escaped into `recv_events()`'s `except Exception:` safety net.

## Fix
Catch `EOFError` around `self.recv_messages.put(event)` in `Connection.process_event()` and add concurrency regression test `test_close_socket_during_recv_events` in `tests/sync/test_connection.py`.

## Verification (Rewind)
- **Before**: `rewind py check --venv .venv --runner pytest --jobs 2 --seeds 30 --preempt-on line -- -k "ClientConnectionTests and test_close_socket_during_recv_events" tests/sync/test_connection.py` -> **1/30 failed** (`seed 23`, run `6cf4192fc7e2ab9d`, `decidingStep: 414`; `rewind where` confirmed `T1` paused after releasing `protocol_mutex` at `connection.py:909` while `T0` ran `recv_messages.close()` at `messages.py:340`, causing `T1` to raise `EOFError` at `messages.py:291`).
- **After**: `rewind py check --venv .venv --runner pytest --jobs 2 --seeds 200 --preempt-on line -- -k "ClientConnectionTests and test_close_socket_during_recv_events" tests/sync/test_connection.py` -> **200/200 passed, 0 failed** (including previously failing seed 23; 95% CI failure rate < 1.5%).
- **Uninstrumented**: `python -m unittest tests.sync.test_connection tests.sync.test_messages tests.sync.test_server` -> **371 tests OK (skipped=2)**.

</details>

#### #3 — Avoid deadlock in Server.shutdown when serve_forever was not called and close selector
- **Branch:** `fix/sync-server-shutdown-without-serve-forever` -> `main` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a deadlock in `websockets.sync.server.Server.shutdown()` (`src/websockets/sync/server.py`) when `serve_forever()` was never invoked (e.g., exiting a `with serve(...) as server:` block early or on an exception), and closes the `selectors.DefaultSelector()` instance in `serve_forever()`'s `finally:` block to avoid leaking a selector file descriptor.

## Root Cause
`Server.shutdown()` unconditionally blocked on `self.socket_closed.wait()`, while `self.socket_closed.set()` was only ever called inside `Server.serve_forever()`'s `finally:` block. If `shutdown()` ran without `serve_forever()` having started, `self.socket_closed` was never set, deadlocking `shutdown()` indefinitely and leaving `self.shutdown_watcher` unclosed. Additionally, `poller = selectors.DefaultSelector()` in `serve_forever()` was never closed.

## Fix
Synchronize `self.serving` and `self.shutting_down` flags under `self.lock` between `serve_forever()` and `shutdown()`:
- If `serve_forever()` was not started when `shutdown()` runs, `shutdown()` sets `self.socket_closed` and closes `self.shutdown_watcher` directly instead of blocking forever.
- If `serve_forever()` starts after `shutdown()` has already begun, it sets `self.socket_closed` and returns early.
- Close `poller.close()` in `serve_forever()`'s `finally:` block.
Added `test_shutdown_without_serve_forever` and `test_shutdown_concurrent_with_serve_forever` in `tests/sync/test_server.py`.

## Verification (Rewind)
- **Before**: `rewind py check --venv .venv --runner pytest --jobs 2 --seeds 5 --timeout-virtual 2s -- -k test_shutdown_without_serve_forever tests/sync/test_server.py` -> **5/5 failed** (first failure: `seed 0`, run `a4cb196095659571`, `Deadlock detected at step 1: T0(holds=[], waits=event:1)` at `src/websockets/sync/server.py:397`).
- **After**:
  - `rewind py check --venv .venv --runner pytest --jobs 2 --seeds 200 --timeout-virtual 2s -- -k test_shutdown_without_serve_forever tests/sync/test_server.py` -> **200/200 passed, 0 failed** (95% CI failure rate < 1.5%).
  - `rewind py check --venv .venv --runner pytest --jobs 2 --seeds 200 --preempt-on line -- -k test_shutdown_concurrent_with_serve_forever tests/sync/test_server.py` -> **200/200 passed, 0 failed** (95% CI failure rate < 1.5%).
- **Uninstrumented**: `python -m unittest tests.sync.test_server` -> **65 tests OK**.

</details>

### `tkem/cachetools` (fork `uhvesta/cachetools`, 2 PRs)

#### #1 — Fix race condition in _Unbound.__pop_receiver for concurrent keyword-receiver calls
- **Branch:** `fix/unbound-pop-receiver-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a lazy-initialization race condition in `_Unbound.__pop_receiver` (`src/cachetools/_descriptor.py`) when multiple threads concurrently invoke a `@cachedmethod`-decorated method through the class with the receiver passed as a keyword argument (e.g. `Cached.method(self=obj, ...)`).

## Root Cause
`_Unbound.__pop_receiver` previously assigned `self.__receiver = ""` *before* calling `inspect.signature(self)`:
- Thread A sees `self.__receiver is None`, assigns `self.__receiver = ""`, and yields inside `inspect.signature(self)`.
- Thread B enters `__pop_receiver`, observes `self.__receiver is not None` (`""`), skips inspection, and runs `kwargs.pop("", None)` -> `None`.
- `_Unbound.__call__` then raises `TypeError: Cannot call @cachedmethod through the class without an instance`.

## Fix
Compute the receiver parameter name in a local variable `receiver = ""` and only publish `self.__receiver = receiver` after `inspect.signature(self)` completes. Added a regression test `ThreadingTest.test_cachedmethod_unbound_keyword_receiver`.

## Verification (Rewind)
- **Before**: `rewind py check --venv .venv --jobs 2 --seeds 30 -- -k test_cachedmethod_unbound_keyword_receiver tests/test_threading.py` -> **1/30 failed** (`seed 16`, run `468cf2ab9994431b`, `decidingStep: 83` at `src/cachetools/_descriptor.py:165`; `rewind where` confirmed `T5` paused in `inspect.signature(self)` at line 159 after writing `""` at line 157 while `T3` observed `""` and raised `TypeError`).
- **After**: `rewind py check --venv .venv --jobs 2 --seeds 200 -- -k test_cachedmethod_unbound_keyword_receiver tests/test_threading.py` -> **200/200 passed, 0 failed** (including re-running previously failing seed 16; 95% CI failure rate < 1.5%).
- **Uninstrumented**: `pytest` -> **501 passed**.

</details>

#### #2 — Prevent stale writeback after cache_clear() in locked and condition decorators
- **Branch:** `fix/cache-clear-stale-writeback` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a concurrency race in `_LockedMixin`, `_ConditionMixin`, `_LockedInfoMixin`, and `_ConditionInfoMixin` (`src/cachetools/_decorator.py`) where a concurrent `cache_clear()` during an in-flight cache miss allows the completing thread to write a stale pre-clear result back into the cleared cache.

## Root Cause
The locked and condition decorators release `self.cache_lock` while invoking `self.__func(*args, **kwargs)`. Under the following interleaving:
1. Thread 1 misses on `cache[key]`, releases the lock, and reads pre-clear state (`1`).
2. Thread 2 mutates underlying state (`2`) and calls `func.cache_clear()` (clearing `cache`, and resetting `hits = misses = 0` in `*InfoMixin`).
3. Thread 1 finishes, re-acquires the lock, and unconditionally stores the stale value `1` into `cache`.

Subsequent calls observe stale `1` instead of `2`, and in `*InfoMixin` `cache_info()` becomes inconsistent (`hits=0, misses=0, currsize=1`).

## Fix
Track a monotonic `self.__epoch` counter under `self.cache_lock` across all four locked/condition mixins, incremented in `cache_clear()`. Capture `epoch = self.__epoch` on miss and skip caching the computed value if `epoch != self.__epoch` when re-acquiring the lock (still clearing `self.__pending[key]` and calling `cond.notify_all()` in `_Condition*Mixin`). Added regression test `ThreadingTest.test_cached_clear_race` covering all 4 `(info, condition)` combinations.

## Verification (Rewind)
- **Before**: `rewind py check --venv .venv --jobs 2 --seeds 30 --preempt-on line --strategy all -- -k test_cached_clear_race tests/test_threading.py` -> **1/30 failed** (`seed 24`, run `5cfa214ec34bb17d`, `decidingStep: 28` at `src/cachetools/_decorator.py:62`; `rewind where` confirmed `T1` read stale `1` before `T2` updated state to `2` and ran `cache_clear()`, after which `T1` cached `1`).
- **After**: `rewind py check --venv .venv --jobs 2 --seeds 200 --preempt-on line --strategy all -- -k test_cached_clear_race tests/test_threading.py` -> **200/200 passed, 0 failed** (including re-running previously failing seed 24; 95% CI failure rate < 1.5%).
- **Uninstrumented**: `pytest` -> **501 passed**.

</details>

### `encode/httpx` (fork `uhvesta/httpx`, 2 PRs)

#### #1 — Fix DigestAuth nonce-count race across concurrent threads and async tasks
- **Branch:** `fix/digest-auth-concurrency` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes concurrency races in `httpx.DigestAuth` (`httpx/_auth.py`) where concurrent threads or overlapping async requests reusing a shared `DigestAuth` instance could send duplicate `nc` (nonce count) values or spuriously reset `_nonce_count = 1`.

## Root Cause
1. **Multi-threaded race**: `DigestAuth._build_auth_header` read `self._nonce_count`, computed the client nonce, and incremented `self._nonce_count += 1` without synchronization, allowing concurrent threads on a shared `httpx.Client` to emit identical `nc` values.
2. **Concurrent 401 reset race (sync & async)**: When multiple concurrent requests entered `DigestAuth.auth_flow` before `_last_challenge` was populated and suspended at `yield request`, the first 401 initialized `_last_challenge` and advanced `_nonce_count`. When overlapping 401 responses arrived for the *same* challenge, `auth_flow` unconditionally reset `self._nonce_count = 1`, reusing `nc=00000001`.

## Fix
Guard `_last_challenge` and `_nonce_count` transitions with `self._lock = threading.Lock()` (never held across `yield`). Snapshot `sent_challenge` and atomically allocate `nonce_count` under the lock, and on 401 only reset `_nonce_count = 1` when `self._last_challenge != challenge or sent_challenge == challenge`. Added `test_digest_auth_concurrent_threads` and `test_digest_auth_concurrent_async` in `tests/client/test_auth.py`.

## Verification (Rewind)
- **Before**:
  - `rewind py check --venv .venv --jobs 2 --seeds 30 --strategy pct --preempt-on line -- tests/client/test_auth.py -k "test_digest_auth_concurrent"` -> **30/30 failed** (`seed 0`, run `6574ba8a657ba9e7-2`, duplicate `nc=00000001` in async concurrent 401).
  - `rewind py check --venv .venv --jobs 2 --seeds 30 --strategy pct --preempt-on line -- tests/client/test_auth.py -k "test_digest_auth_concurrent_threads"` -> **1/30 failed** (`seed 20`, run `b30d8f701c76e8fc-2`, duplicate `nc=0000000a` across threads).
- **After**: `rewind py check --venv .venv --jobs 2 --seeds 200 --strategy pct --preempt-on line -- tests/client/test_auth.py -k "test_digest_auth_concurrent"` -> **200/200 passed, 0 failed** (including all 30 previously failing schedules; 95% CI failure rate < 1.5%).
- **Uninstrumented**: `pytest -q tests/test_auth.py tests/client/test_auth.py tests/client/test_async_client.py tests/client/test_redirects.py` -> **173 passed, 1 skipped**.

</details>

#### #2 — Synchronize Cookies jar accesses to prevent concurrent delete and iteration races
- **Branch:** `fix/cookies-thread-safety` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes thread-safety and TOCTOU races in `httpx.Cookies` (`httpx/_models.py`) when a shared `httpx.Client` (or `Cookies` instance) is accessed concurrently from multiple threads.

## Root Cause
While stdlib `http.cookiejar.CookieJar.set_cookie`, `extract_cookies`, and `add_cookie_header` acquire `self.jar._cookies_lock` (`RLock`), `CookieJar.__iter__`, `CookieJar.__len__`, and `CookieJar.clear` do **not** acquire `_cookies_lock`:
1. `Cookies.delete(name)` iterated `self.jar` to collect matching cookies and then called `self.jar.clear(...)` for each match without locking. Two concurrent threads calling `cookies.delete("session")` both collect the same cookie, causing the second thread to crash with `KeyError('session')`.
2. `Cookies.__init__` (copying cookies on every request via `BaseClient._merge_cookies`), `get`, `clear`, `update`, `__len__`, `__iter__`, `__bool__`, and `__repr__` all iterated or mutated `self.jar` without holding `_cookies_lock`.

## Fix
Synchronize `Cookies` operations using `self.jar._cookies_lock` (falling back to a per-instance `threading.RLock()` for custom jars), snapshotting cookies via `_snapshot()` in `__init__` and `update` before acquiring the destination lock to avoid lock-order inversion, and snapshotting cookie names in `__iter__`. Added `test_cookies_concurrent_delete` and `test_cookies_concurrent_client_requests` in `tests/client/test_cookies.py`.

## Verification (Rewind)
- **Before**: `rewind py check --venv .venv --jobs 2 --seeds 30 --strategy wakeup --preempt-on line -- tests/client/test_cookies.py -k "test_cookies_concurrent"` -> **23/30 failed** (first failure: `seed 1`, run `b3daac618ba3e10f`, `KeyError('session')` at `httpx/_models.py:1189`).
- **After**: `rewind py check --venv .venv --jobs 2 --seeds 200 --strategy wakeup --preempt-on line -- tests/client/test_cookies.py -k "test_cookies_concurrent"` -> **200/200 passed, 0 failed** (re-ran all 25 previously failing schedules; 95% CI failure rate < 1.5%).
- **Uninstrumented**: `pytest -v tests/models/test_cookies.py tests/client/test_cookies.py` -> **16 passed**.

</details>

### `aio-libs/janus` (fork `uhvesta/janus`, 2 PRs)

#### #1 — Fix Queue.wait_closed() race with concurrent shutdown and pending done callbacks
- **Branch:** `fix/wait-closed-pending-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes two concurrency races in `Queue.wait_closed()` (`janus/__init__.py`) that caused `await q.wait_closed()` to return while `q.closed` was still `False` (pending notifier tasks or their done callbacks still running).

## Root Cause
1. `Queue.shutdown()` sets `self._is_shutdown = True` under `self._sync_mutex` before invoking `self._notify_async(...)`. `Queue.wait_closed()` previously checked `if not self._is_shutdown:` *without* acquiring `self._sync_mutex`, allowing `wait_closed()` to observe `_is_shutdown == True`, yield `await asyncio.sleep(0)`, see `self._pending` empty, and return before `shutdown()` had scheduled `_notify_async()` callbacks.
2. `Queue.wait_closed()` only checked `self._pending` once (`if not self._pending: return; await asyncio.wait(self._pending)`). If a `_do_async_notifier` task completed before `asyncio.wait(self._pending)` ran (so `task.done() == True`, while its `self._pending.remove` done-callback had not yet fired on the loop), `asyncio.wait()` returned without yielding and left `self._pending` non-empty (`q.closed == False`). Tasks added to `self._pending` while `asyncio.wait()` was suspended were also missed.

## Fix
Check `self._is_shutdown` under `with self._sync_mutex:` in `Queue.wait_closed()`, and loop `while self._pending:` with `await asyncio.wait(self._pending)` and `if self._pending: await asyncio.sleep(0)` until all pending notifier tasks and their done callbacks drain. Added `test_wait_closed_during_graceful_shutdown` and `test_wait_closed_concurrent_close_from_thread` in `tests/test_mixed.py`.

## Verification (Rewind)
- **Before**: `rewind py check --venv .venv --jobs 2 --seeds 30 --strategy all --preempt-on line -- -o addopts= -k "test_wait_closed_during_graceful_shutdown or test_wait_closed_concurrent_close_from_thread" tests/test_mixed.py` -> failed (`run c6a6af3f132dfaf2` 12/30 failed, `decidingStep: 76`; `run 5cb6cff8ee54a112` 3/30 failed, `decidingStep: 265` at `janus/__init__.py:158 lock.release`).
- **After**: `rewind py check --venv .venv --jobs 2 --seeds 200 --strategy all --preempt-on line -- -o addopts= -k "test_wait_closed_during_graceful_shutdown or test_wait_closed_concurrent_close_from_thread" tests/test_mixed.py` -> **200/200 passed, 0 failed** (including all 13 previously failing schedules; 95% CI failure rate < 1.5%).
- **Uninstrumented**: `pytest -q` -> **105 passed**; `mypy janus` -> 0 issues; `ruff check janus tests` -> passed.

</details>

#### #2 — Fix Queue._notify_async() TOCTOU race with concurrent loop.close()
- **Branch:** `fix/notify-async-closed-loop-race` -> `master` | **State:** `open` | **Date:** 2026-12-13

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes a TOCTOU race condition in `Queue._notify_async()` (`janus/__init__.py`) when a synchronous thread calls `sync_q.put()`/`get()`/`close()` concurrently with `loop.close()` on the event-loop thread.

## Root Cause
`Queue._notify_async()` checked `if loop is None or loop.is_closed(): return` before calling `loop.call_soon_threadsafe(self._setup_async_notifier, loop, method)`. If the event-loop thread closes `loop` between those two statements, `loop.call_soon_threadsafe(...)` raises `RuntimeError: Event loop is closed` in the synchronous caller.

## Fix
Wrap `loop.call_soon_threadsafe(...)` in `try: ... except RuntimeError:` and suppress the error only when `loop.is_closed()` is `True`. Added regression test `test_notify_async_race_with_loop_close` in `tests/test_sync.py`.

## Verification (Rewind)
- **Before**: `rewind py check --venv .venv --jobs 2 --seeds 50 --strategy all --preempt-on line -- -o addopts= -k test_notify_async_race_with_loop_close tests/test_sync.py` -> **1/50 failed** (`seed 4`, run `8c5299b0fa463566`, `decidingStep: 65`).
  - **Counterfactual causal proof**: `rewind prove 8c5299b0fa463566` -> **`PROVEN_CAUSAL`** (`causeKind=single_schedule_switch`, `minimalDiffSize=1`, `pivot: step=65 pass=T1(loc=janus/__init__.py:265) fail=T0(loc=tests/test_sync.py:459)`).
- **After**: `rewind py check --venv .venv --jobs 2 --seeds 200 --strategy all --preempt-on line -- -o addopts= -k test_notify_async_race_with_loop_close tests/test_sync.py` -> **200/200 passed, 0 failed** (including previously failing seed 4; 95% CI failure rate < 1.5%).
- **Uninstrumented**: `pytest -q` -> **104 passed**; `mypy janus` -> 0 issues; `ruff check janus tests` -> passed.

</details>

### `encode/httpcore` (fork `uhvesta/httpcore`, 1 PRs)

#### #1 — Synchronize HTTP/2 stream ID allocation and header transmission
- **Branch:** `fix/http2-stream-id-race` -> `master` | **State:** `open` | **Date:** 2026-12-12

<details>
<summary>Full PR description & root cause</summary>

## Summary
Fixes an unsynchronized HTTP/2 stream ID allocation race in `HTTP2Connection.handle_request` (`httpcore/_sync/http2.py`) and `AsyncHTTP2Connection.handle_async_request` (`httpcore/_async/http2.py`).

## Root Cause
- `h2.connection.H2Connection.get_next_available_stream_id()` only returns `highest_outbound_stream_id + 2`; it does **not** advance `highest_outbound_stream_id` until `self._h2_state.send_headers(stream_id, ...)` runs inside `_send_request_headers()`.
- Because `get_next_available_stream_id()`, `self._events[stream_id] = []`, and `_send_request_headers()` executed without mutual exclusion after acquiring `_max_streams_semaphore`, concurrent threads (or async tasks yielding inside an async `Trace("send_request_headers")` callback) could obtain the **same `stream_id`**, overwrite each other's `self._events[stream_id]`, and fail with `LocalProtocolError(ProtocolError('Invalid input StreamInputs.SEND_HEADERS in state 5'))` followed by `KeyError(3)`.

## Fix
- Added `self._stream_lock` (`AsyncLock` / `Lock` via `scripts/unasync.py`) held across `get_next_available_stream_id()`, `self._events[stream_id] = []`, and `_send_request_headers()`.
- Guarded `_response_closed(stream_id)` in the `except BaseException:` handler with `if stream_id is not None:`.
- Added regression tests `test_http2_concurrent_requests` in `tests/_async/test_http2.py` and `tests/_sync/test_http2.py`.

## Rewind Evidence (Pre-Fix)
- **Plain uninstrumented `pytest`:** `1 passed in 0.05s` (race masked by narrow timing window).
- **Rewind (`rewind check --runtime python --venv .venv --runner pytest --no-warm-pool --preempt-on line --all-deterministic --seeds 50 --jobs 2 -- tests/_sync/test_http2.py::test_http2_concurrent_requests`):**
  - **Failure rate:** `30/50` seeds failed (`60%`, 50 distinct schedules, first failing run `707966f6`).
  - **Localization (`rewind where 707966f6 --step 263`):** `step 263` decides it (`T2` at `httpcore/_sync/http2.py:134`, passing fork at step 262 `f2e45afa`), followed by `step 264` `diag.data_race` on `dict:3[3]` (`threads=T1,T2`, write/write at `httpcore/_sync/http2.py:135`).

## Verification (Post-Fix)
- **Rewind 200-seed proof:** `200/200` passed, `0` failed (`200` distinct schedules, `valid=200`, 95% CI upper bound `< 1.5%`, `ci95_ub=0.0149`), including replaying all 50 previously failing `(seed, strategy)` pairs first.
- **`scripts/unasync.py --check`:** passed.
- **Uninstrumented full `pytest` suite:** `216 passed, 6 xpassed in 1.96s`.

</details>

### `celery/kombu` (fork `uhvesta/kombu`, 1 PRs)

#### #1 — Fix Resource.acquire() pool-limit race, retry_over_time() deadline off-by-one, and warnings.filters leaks
- **Branch:** `fix/rewind-resource-acquire-race-and-timeout` -> `main` | **State:** `open` | **Date:** 2026-12-10

<details>
<summary>Full PR description & root cause</summary>

## Summary

Three genuine concurrency, timing, and test-state bugs discovered and formally verified in Kombu using Rewind (`rewind check`, `rewind prove`, and `--check-state-leak`):

1. **Production TOCTOU / check-then-act race in `Resource.acquire()` exceeding `pool.limit` (`kombu/resource.py`)**
   - `Resource.acquire()` popped a resource from `self._resource` and ran `self.prepare(R)` before recording it in `self._dirty`. A concurrent `acquire(block=False)` observing `Empty` could enter `_add_when_empty()`, see `len(self._dirty) < self.limit`, and allocate an extra resource beyond `pool.limit`.
   - **Causal proof**: `rewind prove` → `PROVEN_CAUSAL` (`single_schedule_switch`, `|Δ|=1`, `commonPrefixSteps=45`, `probesExecuted=10`).
   - **Fix**: Synchronize checkout, in-flight accounting (`self._in_flight`), and `_add_when_empty()` limit checks with `self._lock = threading.RLock()` without holding the lock across `self.prepare(R)` or blocking `get(block=True)`. Added regression test `test_concurrent_acquire_respects_limit` in `t/unit/test_pools.py`.
2. **Production off-by-one timeout boundary in `retry_over_time()` (`kombu/utils/functional.py:369`)**
   - Checked `if end and time() > end:` instead of `if end and time() >= end:`, allowing an extra retry past the configured deadline when `time() == end`.
3. **Global `warnings.filters` state leaks (`t/unit/transport/virtual/test_base.py`, `t/unit/test_pidbox.py`)**
   - Both tests called `warnings.resetwarnings()` outside `with warnings.catch_warnings(record=True):`, wiping global warning filters for subsequent tests. Moved `resetwarnings()` inside the context manager.

## Verification
- `rewind prove --verify`: `FIXED` (`probesExecuted=5`)
- `rewind check --strategy wakeup --detect-races --detect-lock-cycles --detect-check-then-act --seeds 200`: `200/200` passed on `test_concurrent_acquire_respects_limit` and `test_connection_failover`
- `pytest --rewind-check-state-leak`: `102 passed` (0 state-leak errors)
- Uninstrumented pytest across all affected files: `332 passed, 6 skipped`

</details>

## Fork Cleanup List (39 Temporary Hunt Forks)

These 39 forks are strictly the December 2026 OSS hunt forks (excluding pre-December personal forks). After granting `delete_repo` scope (`gh auth refresh -h github.com -s delete_repo`), they can be deleted with:

```bash
for repo in \
  uhvesta/pykka \
  uhvesta/resilience4j \
  uhvesta/concurrency-limits \
  uhvesta/micrometer \
  uhvesta/eureka \
  uhvesta/tracing \
  uhvesta/zuul \
  uhvesta/ktor \
  uhvesta/sdk-java \
  uhvesta/mongo-java-driver \
  uhvesta/spring-security \
  uhvesta/dgs-framework \
  uhvesta/apscheduler \
  uhvesta/watchdog \
  uhvesta/disruptor \
  uhvesta/agrona \
  uhvesta/okio \
  uhvesta/kombu \
  uhvesta/hollow \
  uhvesta/reactor-pool \
  uhvesta/urllib3 \
  uhvesta/context-propagation \
  uhvesta/client_python \
  uhvesta/httpcore \
  uhvesta/failsafe \
  uhvesta/junit-pioneer \
  uhvesta/tenacity \
  uhvesta/aiosqlite \
  uhvesta/anyio \
  uhvesta/aiofiles \
  uhvesta/retrofit \
  uhvesta/janus \
  uhvesta/python-diskcache \
  uhvesta/websockets \
  uhvesta/httpx \
  uhvesta/cachetools \
  uhvesta/commons-lang \
  uhvesta/caffeine \
  uhvesta/JCTools; do
  gh repo delete "$repo" --yes
done
```


## Additional Fork PRs (December 14, 2026)

1. **`encode/httpcore` (`uhvesta/httpcore#2`)** — `fix/http2-max-streams-deadlock-and-init-race` -> `master` (`https://github.com/uhvesta/httpcore/pull/2`)
   - Fixed HTTP/2 `SETTINGS_MAX_CONCURRENT_STREAMS` shrink deadlock (blocking on `_max_streams_semaphore.acquire()` while holding `_read_lock`), concurrent `_init_lock` failure/cancellation race raising raw `h2.exceptions.ProtocolError` instead of `ConnectionNotAvailable`, and pre-stream cleanup/state locking. Verified `200/200` Rewind seeds + 223 pytest (100% coverage) + mypy/ruff.
2. **`celery/kombu` (`uhvesta/kombu#2`)** — `fix/transport-bind-races-memoize-and-test-isolation` -> `main` (`https://github.com/uhvesta/kombu/pull/2`)
   - Fixed filesystem exchange bind TOCTOU/`"wb"` truncation race, in-memory transport `self.queues` check-then-act race, `memoize` hit/miss stat races, and test state/FD isolation. Verified `200/200` Rewind seeds across all targets + 2,182 pytest + flake8/mypy.
3. **`prometheus/client_python` (`uhvesta/client_python#4`)** — `fix/resource-leaks-mmap-wsgi-and-tests` -> `master` (`https://github.com/uhvesta/client_python/pull/4`)
   - Fixed `MmapedDict` mmap/FD leaks on capacity growth and init failure, WSGI server socket & HTTP response leaks, `GraphiteBridge.push` socket leak, and 46 leaked sockets / IPv4-IPv6 `localhost` collision in `TestPushGateway`/`TestWsgiTLS`. Verified `200/200` Rewind seeds + 502 pytest + flake8/mypy.
