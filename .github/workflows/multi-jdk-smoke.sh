#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: multi-jdk-smoke.sh [options]

Options / Environment Variables:
  --java-home-bin PATH   Directory containing java/javac/javap (env: JAVA_HOME_BIN)
  --java-home PATH       JDK home directory (env: JAVA_HOME)
  --agent-jar PATH       Path to rewind-agent-all.jar (env: AGENT_JAR)
  --tracer-jar PATH      Path to rewind-io-tracer.jar (env: TRACER_JAR)
  --work-dir PATH        Working directory (env: SMOKE_WORK_DIR; default: mktemp -d)
  --semdiff-dir PATH     Differential semantics fixtures (env: SEMDIFF_DIR;
                         default: java/rewind-agent/src/test/resources/semdiff)
  --keep                Keep auto-created SMOKE_WORK_DIR on exit
  -h, --help             Show this help message
EOF
}

JAVA_HOME_BIN="${JAVA_HOME_BIN:-}"
JAVA_HOME="${JAVA_HOME:-}"
AGENT_JAR="${AGENT_JAR:-java/rewind-agent/build/libs/rewind-agent-all.jar}"
TRACER_JAR="${TRACER_JAR:-java/rewind-gradle-plugin/build/libs/rewind-io-tracer.jar}"
SMOKE_WORK_DIR="${SMOKE_WORK_DIR:-}"
SEMDIFF_DIR="${SEMDIFF_DIR:-java/rewind-agent/src/test/resources/semdiff}"
KEEP_WORK_DIR=false

while [[ $# -gt 0 ]]; do
  case "$1" in
    --java-home-bin)
      JAVA_HOME_BIN="$2"
      shift 2
      ;;
    --java-home-bin=*)
      JAVA_HOME_BIN="${1#*=}"
      shift
      ;;
    --java-home)
      JAVA_HOME="$2"
      shift 2
      ;;
    --java-home=*)
      JAVA_HOME="${1#*=}"
      shift
      ;;
    --agent-jar)
      AGENT_JAR="$2"
      shift 2
      ;;
    --agent-jar=*)
      AGENT_JAR="${1#*=}"
      shift
      ;;
    --tracer-jar)
      TRACER_JAR="$2"
      shift 2
      ;;
    --tracer-jar=*)
      TRACER_JAR="${1#*=}"
      shift
      ;;
    --work-dir|--smoke-work-dir)
      SMOKE_WORK_DIR="$2"
      shift 2
      ;;
    --work-dir=*|--smoke-work-dir=*)
      SMOKE_WORK_DIR="${1#*=}"
      shift
      ;;
    --semdiff-dir)
      SEMDIFF_DIR="$2"
      shift 2
      ;;
    --semdiff-dir=*)
      SEMDIFF_DIR="${1#*=}"
      shift
      ;;
    --keep)
      KEEP_WORK_DIR=true
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: Unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if ! command -v python3 >/dev/null 2>&1; then
  echo "ERROR: python3 is required by multi-jdk-smoke.sh" >&2
  exit 1
fi

abs_path() {
  python3 -c 'import os, sys; print(os.path.abspath(sys.argv[1]))' "$1"
}

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

# Resolve JAVA_BIN, JAVAC_BIN, JAVAP_BIN
if [[ -n "$JAVA_HOME_BIN" ]]; then
  if [[ -d "$JAVA_HOME_BIN" ]]; then
    BIN_DIR="$JAVA_HOME_BIN"
  elif [[ -x "$JAVA_HOME_BIN" ]]; then
    BIN_DIR="$(dirname "$JAVA_HOME_BIN")"
  else
    fail "JAVA_HOME_BIN is neither a directory nor an executable: $JAVA_HOME_BIN"
  fi
  JAVA_BIN="$BIN_DIR/java"
  JAVAC_BIN="$BIN_DIR/javac"
  JAVAP_BIN="$BIN_DIR/javap"
elif [[ -n "$JAVA_HOME" ]]; then
  JAVA_BIN="$JAVA_HOME/bin/java"
  JAVAC_BIN="$JAVA_HOME/bin/javac"
  JAVAP_BIN="$JAVA_HOME/bin/javap"
else
  JAVA_BIN="$(command -v java || true)"
  [[ -n "$JAVA_BIN" ]] || fail "Could not find java on PATH and JAVA_HOME/JAVA_HOME_BIN not set"
  BIN_DIR="$(dirname "$JAVA_BIN")"
  if [[ -x "$BIN_DIR/javac" ]]; then
    JAVAC_BIN="$BIN_DIR/javac"
  else
    JAVAC_BIN="$(command -v javac || true)"
  fi
  if [[ -x "$BIN_DIR/javap" ]]; then
    JAVAP_BIN="$BIN_DIR/javap"
  else
    JAVAP_BIN="$(command -v javap || true)"
  fi
fi

[[ -x "$JAVA_BIN" ]] || fail "java executable not found or not executable: $JAVA_BIN"
[[ -x "$JAVAC_BIN" ]] || fail "javac executable not found or not executable: $JAVAC_BIN"
[[ -x "$JAVAP_BIN" ]] || fail "javap executable not found or not executable: $JAVAP_BIN"

[[ -f "$AGENT_JAR" ]] || fail "AGENT_JAR not found: $AGENT_JAR"
[[ -f "$TRACER_JAR" ]] || fail "TRACER_JAR not found: $TRACER_JAR"
AGENT_JAR="$(abs_path "$AGENT_JAR")"
TRACER_JAR="$(abs_path "$TRACER_JAR")"

AUTO_CREATED_WORK_DIR=false
if [[ -z "$SMOKE_WORK_DIR" ]]; then
  SMOKE_WORK_DIR="$(mktemp -d)"
  AUTO_CREATED_WORK_DIR=true
else
  mkdir -p "$SMOKE_WORK_DIR"
  SMOKE_WORK_DIR="$(abs_path "$SMOKE_WORK_DIR")"
fi

cleanup() {
  if [[ "$AUTO_CREATED_WORK_DIR" == "true" && "$KEEP_WORK_DIR" != "true" ]]; then
    rm -rf "$SMOKE_WORK_DIR"
  fi
}
trap cleanup EXIT

VERSION_PROPS="$("$JAVA_BIN" -XshowSettings:properties -version 2>&1 || true)"
MAJOR="$(python3 -c '
import re, sys
text = sys.stdin.read()
spec = None
for pat in [
    r"java\.specification\.version\s*=\s*([^\s]+)",
    r"java\.version\s*=\s*([^\s]+)",
    r"version\s+\"([^\"]+)\"",
]:
    m = re.search(pat, text)
    if m:
        spec = m.group(1).strip()
        break
if not spec:
    sys.exit(1)
if spec.startswith("1."):
    m = re.match(r"1\.(\d+)", spec)
else:
    m = re.match(r"(\d+)", spec)
if not m:
    sys.exit(1)
print(int(m.group(1)))
' <<< "$VERSION_PROPS" || true)"

if [[ -z "$MAJOR" || ! "$MAJOR" =~ ^[0-9]+$ || "$MAJOR" -lt 8 ]]; then
  echo "$VERSION_PROPS" >&2
  fail "Unable to detect valid JDK major version (>= 8)"
fi

echo "=== RewindJVM Multi-JDK Smoke ==="
echo "JAVA_BIN:   $JAVA_BIN"
echo "JAVAC_BIN:  $JAVAC_BIN"
echo "JAVAP_BIN:  $JAVAP_BIN"
echo "JDK_MAJOR:  $MAJOR"
echo "AGENT_JAR:  $AGENT_JAR"
echo "TRACER_JAR: $TRACER_JAR"
echo "WORK_DIR:   $SMOKE_WORK_DIR"

SRC_DIR="$SMOKE_WORK_DIR/src"
CLASSES_DIR="$SMOKE_WORK_DIR/classes"
WORK_IO_DIR="$SMOKE_WORK_DIR/work-io"
RUNS_DIR="$SMOKE_WORK_DIR/runs"
REWIND_HOME_DIR="$SMOKE_WORK_DIR/rewind-home"
mkdir -p "$SRC_DIR/smoke" "$CLASSES_DIR" "$WORK_IO_DIR" "$RUNS_DIR" "$REWIND_HOME_DIR"

# 1. Write Java smoke targets
cat > "$SRC_DIR/smoke/SmokeTarget.java" <<'EOF'
package smoke;

import java.io.BufferedReader;
import java.io.File;
import java.io.FileReader;
import java.io.FileWriter;
import java.net.ServerSocket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.HashMap;
import java.util.Map;
import java.util.Random;
import java.util.concurrent.atomic.AtomicInteger;

public class SmokeTarget {
    public static void main(String[] args) throws Exception {
        String ioDirStr = System.getProperty("smoke.workIoDir");
        if ((ioDirStr == null || ioDirStr.isEmpty()) && args.length > 0) {
            ioDirStr = args[0];
        }
        if (ioDirStr == null || ioDirStr.isEmpty()) {
            throw new IllegalArgumentException("Missing smoke.workIoDir or args[0]");
        }
        Path ioDir = Paths.get(ioDirStr);
        Files.createDirectories(ioDir);

        final AtomicInteger shared = new AtomicInteger(0);
        Runnable worker = new Runnable() {
            @Override
            public void run() {
                int cur = shared.get();
                if (cur < 10) {
                    shared.set(cur + 1);
                }
                try {
                    Thread.sleep(5);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
            }
        };
        Thread t1 = new Thread(worker, "smoke-t1");
        Thread t2 = new Thread(worker, "smoke-t2");
        t1.start();
        t2.start();
        t1.join();
        t2.join();

        Map<String, Integer> map = new HashMap<String, Integer>();
        map.put("alpha", 1);
        map.put("beta", 2);
        map.put("gamma", 3);
        map.put("delta", 4);
        map.put("epsilon", 5);
        map.put("zeta", 6);
        StringBuilder order = new StringBuilder();
        for (String key : map.keySet()) {
            if (order.length() > 0) {
                order.append(',');
            }
            order.append(key);
        }
        System.out.println("HASHMAP_ORDER=" + order.toString());

        try (ServerSocket ss = new ServerSocket(0)) {
            if (ss.getLocalPort() <= 0) {
                throw new AssertionError("Expected valid local port");
            }
        }

        int rnd = new Random().nextInt();
        byte[] payload = ("smoke-" + rnd).getBytes(StandardCharsets.UTF_8);
        Path nioFile = ioDir.resolve("nio-smoke.txt");
        Files.write(nioFile, payload);
        byte[] readBack = Files.readAllBytes(nioFile);
        if (readBack.length != payload.length) {
            throw new AssertionError("NIO read/write length mismatch");
        }

        File ioFile = ioDir.resolve("legacy-smoke.txt").toFile();
        try (FileWriter fw = new FileWriter(ioFile)) {
            fw.write("legacy-ok\n");
        }
        StringBuilder legacyText = new StringBuilder();
        try (BufferedReader br = new BufferedReader(new FileReader(ioFile))) {
            String line;
            while ((line = br.readLine()) != null) {
                legacyText.append(line);
            }
        }
        if (!"legacy-ok".equals(legacyText.toString())) {
            throw new AssertionError("Legacy FileWriter/FileReader mismatch: " + legacyText);
        }
    }
}
EOF

cat > "$SRC_DIR/smoke/RaceTarget.java" <<'EOF'
package smoke;

public class RaceTarget {
    static int balance = 0;

    public static void main(String[] args) throws Exception {
        balance = 0;
        Runnable r = new Runnable() {
            @Override
            public void run() {
                int cur = balance;
                Thread.yield();
                try {
                    Thread.sleep(1);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
                balance = cur + 1;
            }
        };
        Thread t1 = new Thread(r, "race-1");
        Thread t2 = new Thread(r, "race-2");
        t1.start();
        t2.start();
        t1.join();
        t2.join();
        if (balance != 2) {
            throw new AssertionError("Race detected: balance=" + balance);
        }
    }
}
EOF

cat > "$SRC_DIR/smoke/IoSmokeTarget.java" <<'EOF'
package smoke;

import java.nio.file.Files;
import java.nio.file.Paths;

public class IoSmokeTarget {
    public static void main(String[] args) throws Exception {
        if (args.length < 1) {
            throw new IllegalArgumentException("Expected input file path");
        }
        byte[] bytes = Files.readAllBytes(Paths.get(args[0]));
        if (bytes.length == 0) {
            throw new AssertionError("Expected non-empty input file: " + args[0]);
        }
    }
}
EOF

echo "[compile] Compiling Java 8 targets with $JAVAC_BIN (native target, no --release)..."
"$JAVAC_BIN" -d "$CLASSES_DIR" \
  "$SRC_DIR/smoke/SmokeTarget.java" \
  "$SRC_DIR/smoke/RaceTarget.java" \
  "$SRC_DIR/smoke/IoSmokeTarget.java"

if [[ "$MAJOR" -ge 11 ]]; then
  cat > "$SRC_DIR/smoke/Java11PlusSmokeTarget.java" <<'EOF'
package smoke;

import java.io.BufferedReader;
import java.io.File;
import java.io.FileReader;
import java.io.FileWriter;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.VarHandle;
import java.lang.ref.Cleaner;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.Executor;
import java.util.concurrent.SubmissionPublisher;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;

public class Java11PlusSmokeTarget {
    static final class Holder {
        volatile int value;
    }

    private static final VarHandle VALUE_VH;

    static {
        try {
            VALUE_VH = MethodHandles.lookup().findVarHandle(Holder.class, "value", int.class);
        } catch (ReflectiveOperationException e) {
            throw new ExceptionInInitializerError(e);
        }
    }

    public static void main(String[] args) throws Exception {
        String ioDirStr = System.getProperty("smoke.workIoDir");
        if ((ioDirStr == null || ioDirStr.isEmpty()) && args.length > 0) {
            ioDirStr = args[0];
        }
        if (ioDirStr == null || ioDirStr.isEmpty()) {
            throw new IllegalArgumentException("Missing smoke.workIoDir or args[0]");
        }
        Path ioDir = Paths.get(ioDirStr);
        Files.createDirectories(ioDir);

        Holder holder = new Holder();
        VALUE_VH.setRelease(holder, 41);
        int acquired = (int) VALUE_VH.getAcquire(holder);
        if (acquired != 41) {
            throw new AssertionError("Expected 41, got " + acquired);
        }
        boolean casOk = VALUE_VH.weakCompareAndSet(holder, 41, 42);
        if (!casOk || (int) VALUE_VH.getAcquire(holder) != 42) {
            throw new AssertionError("weakCompareAndSet failed");
        }

        Cleaner cleaner = Cleaner.create();
        final AtomicBoolean cleaned = new AtomicBoolean(false);
        Object cleanTarget = new Object();
        Cleaner.Cleanable cleanable = cleaner.register(cleanTarget, () -> cleaned.set(true));
        cleanable.clean();
        if (!cleaned.get()) {
            throw new AssertionError("Cleaner did not run");
        }

        SubmissionPublisher<String> publisher = new SubmissionPublisher<>();
        AtomicReference<String> received = new AtomicReference<>();
        CompletableFuture<Void> subDone = publisher.consume(received::set);
        publisher.submit("pub-ok");
        publisher.close();
        subDone.get();
        if (!"pub-ok".equals(received.get())) {
            throw new AssertionError("SubmissionPublisher mismatch: " + received.get());
        }

        Path stringFile = ioDir.resolve("java11-string.txt");
        Files.writeString(stringFile, "java11-nio", StandardCharsets.UTF_8);
        String nioRead = Files.readString(stringFile, StandardCharsets.UTF_8);
        if (!"java11-nio".equals(nioRead)) {
            throw new AssertionError("Files.readString mismatch: " + nioRead);
        }

        File charsetFile = ioDir.resolve("java11-charset.txt").toFile();
        try (FileWriter fw = new FileWriter(charsetFile, StandardCharsets.UTF_8)) {
            fw.write("java11-rw\n");
        }
        StringBuilder rwContent = new StringBuilder();
        try (BufferedReader br = new BufferedReader(new FileReader(charsetFile, StandardCharsets.UTF_8))) {
            String line;
            while ((line = br.readLine()) != null) {
                rwContent.append(line);
            }
        }
        if (!"java11-rw".equals(rwContent.toString())) {
            throw new AssertionError("FileReader/FileWriter(Charset) mismatch: " + rwContent);
        }

        Map<String, Integer> imMap = Map.of("one", 1, "two", 2, "three", 3);
        Set<String> imSet = Set.of("a", "b", "c");
        int sum = 0;
        for (Map.Entry<String, Integer> e : imMap.entrySet()) {
            sum += e.getValue();
        }
        if (sum != 6 || imSet.size() != 3) {
            throw new AssertionError("Immutable collection check failed");
        }
        int count = 0;
        for (String s : imSet) {
            if (s != null) {
                count++;
            }
        }
        if (count != 3) {
            throw new AssertionError("Set iteration failed");
        }

        Executor delayed = CompletableFuture.delayedExecutor(1, TimeUnit.MILLISECONDS);
        String delayedResult = CompletableFuture.supplyAsync(() -> "delayed-ok", delayed).get();
        if (!"delayed-ok".equals(delayedResult)) {
            throw new AssertionError("delayedExecutor mismatch: " + delayedResult);
        }
    }
}
EOF
  echo "[compile] Compiling Java11PlusSmokeTarget..."
  "$JAVAC_BIN" -d "$CLASSES_DIR" "$SRC_DIR/smoke/Java11PlusSmokeTarget.java"
fi

if [[ "$MAJOR" -ge 21 ]]; then
  cat > "$SRC_DIR/smoke/Java21PlusSmokeTarget.java" <<'EOF'
package smoke;

import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.atomic.AtomicInteger;

public class Java21PlusSmokeTarget {
    public record Point(int x, int y) {}

    public static void main(String[] args) throws Exception {
        Point p = new Point(3, 4);
        if (p.x() + p.y() != 7) {
            throw new AssertionError("Unexpected Point sum");
        }

        final AtomicInteger counter = new AtomicInteger(0);
        Thread vt = Thread.ofVirtual().start(() -> counter.addAndGet(p.x()));
        vt.join();

        try (ExecutorService exec = Executors.newVirtualThreadPerTaskExecutor()) {
            Future<Integer> fut = exec.submit(() -> counter.addAndGet(p.y()));
            int val = fut.get();
            if (val != 7) {
                throw new AssertionError("Expected 7, got " + val);
            }
        }
    }
}
EOF
  echo "[compile] Compiling Java21PlusSmokeTarget..."
  "$JAVAC_BIN" -d "$CLASSES_DIR" "$SRC_DIR/smoke/Java21PlusSmokeTarget.java"
fi

if [[ "$MAJOR" -ge 25 ]]; then
  echo "[javap] Verifying SmokeTarget.class classfile major version 69 on JDK >= 25..."
  JAVAP_OUT="$("$JAVAP_BIN" -v "$CLASSES_DIR/smoke/SmokeTarget.class")"
  if ! grep -Fq "major version: 69" <<< "$JAVAP_OUT"; then
    echo "$JAVAP_OUT" | head -n 30 >&2
    fail "Expected 'major version: 69' in javap output for SmokeTarget.class"
  fi
fi

# Helper functions
write_config_json() {
  local out_path="$1"
  local run_id="$2"
  local run_dir="$3"
  local mode="$4"
  local seed="$5"
  local target="$6"
  local parent_sched="${7:-}"
  local parent_events="${8:-}"
  python3 - "$out_path" "$run_id" "$run_dir" "$mode" "$seed" "$target" "$parent_sched" "$parent_events" <<'PY'
import json, sys
out_path, run_id, run_dir, mode, seed, target, parent_sched, parent_events = sys.argv[1:9]
cfg = {
    "runId": run_id,
    "runDir": run_dir,
    "mode": mode,
    "strategy": "pct",
    "seed": int(seed),
    "depth": 3,
    "maxSteps": 100000,
    "timeoutVirtualNs": 30000000000,
    "target": target,
    "targetKind": "main",
    "recordManifest": True,
}
if parent_sched:
    cfg["parentSchedulePath"] = parent_sched
if parent_events:
    cfg["parentEventsPath"] = parent_events
with open(out_path, "w", encoding="utf-8") as f:
    json.dump(cfg, f, indent=2)
PY
}

assert_log_clean() {
  local log_file="$1"
  local label="$2"
  local pattern
  for pattern in \
    "InaccessibleObjectException" \
    "UnsupportedClassVersionError" \
    "NoSuchMethodError" \
    "[rewind-agent] Warning"; do
    if grep -Fq "$pattern" "$log_file"; then
      cat "$log_file" >&2
      fail "$label output contained forbidden diagnostic '$pattern'"
    fi
  done
}

parse_worker_result() {
  local result_file="$1"
  local field="$2"
  python3 - "$result_file" "$field" <<'PY'
import json, sys
with open(sys.argv[1], "r", encoding="utf-8") as f:
    data = json.load(f)
val = data.get(sys.argv[2], "")
print("" if val is None else val)
PY
}

extract_hashmap_order() {
  local log_file="$1"
  python3 - "$log_file" <<'PY'
import re, sys
with open(sys.argv[1], "r", encoding="utf-8", errors="replace") as f:
    for line in f:
        m = re.match(r"^HASHMAP_ORDER=(.+)$", line.strip())
        if m:
            print(m.group(1))
            sys.exit(0)
sys.exit(1)
PY
}

run_agent_target() {
  local run_dir="$1"
  local run_id="$2"
  local mode="$3"
  local seed="$4"
  local target="$5"
  local with_hardening="$6"
  local parent_sched="${7:-}"
  local parent_events="${8:-}"

  mkdir -p "$run_dir"
  local cfg_path="$run_dir/config.json"
  local log_path="$run_dir/output.log"
  write_config_json "$cfg_path" "$run_id" "$run_dir" "$mode" "$seed" "$target" "$parent_sched" "$parent_events"

  local -a extra_flags=()
  if [[ "$with_hardening" == "true" ]]; then
    extra_flags=(
      --collection-shuffle
      --check-static-mutation
      --detect-port-leaks
      --detect-check-then-act
    )
  fi

  local rc=0
  REWIND_HOME="$REWIND_HOME_DIR" \
    "$JAVA_BIN" \
    -javaagent:"$AGENT_JAR" \
    -Dsmoke.workIoDir="$WORK_IO_DIR" \
    -cp "$CLASSES_DIR" \
    dev.rewind.agent.RewindRunner \
    --config "$cfg_path" \
    ${extra_flags[@]+"${extra_flags[@]}"} >"$log_path" 2>&1 || rc=$?

  return "$rc"
}

# Check 1: SmokeTarget Run 1 (seed 7)
echo "[check 1] SmokeTarget Run 1 (seed=7)..."
RUN1_DIR="$RUNS_DIR/run1"
run_agent_target "$RUN1_DIR" "smoke-run1" "run" 7 "smoke.SmokeTarget" "true" || {
  cat "$RUN1_DIR/output.log" >&2 || true
  fail "SmokeTarget Run 1 exited non-zero"
}
assert_log_clean "$RUN1_DIR/output.log" "SmokeTarget Run 1"
RUN1_RES="$RUN1_DIR/.worker_result.json"
[[ -f "$RUN1_RES" ]] || fail "Missing $RUN1_RES"
RUN1_STATUS="$(parse_worker_result "$RUN1_RES" status)"
RUN1_COUNT="$(parse_worker_result "$RUN1_RES" eventCount)"
RUN1_HASH="$(parse_worker_result "$RUN1_RES" eventHash)"
[[ "$RUN1_STATUS" == "pass" ]] || fail "SmokeTarget Run 1 status expected 'pass', got '$RUN1_STATUS'"
[[ "$RUN1_COUNT" -gt 0 ]] || fail "SmokeTarget Run 1 eventCount expected > 0, got '$RUN1_COUNT'"
[[ -n "$RUN1_HASH" ]] || fail "SmokeTarget Run 1 eventHash is empty"
[[ -s "$RUN1_DIR/manifest.json" ]] || fail "SmokeTarget Run 1 manifest.json missing or empty"
RUN1_ORDER="$(extract_hashmap_order "$RUN1_DIR/output.log")" || fail "Missing HASHMAP_ORDER in Run 1"
echo "  pass: eventCount=$RUN1_COUNT eventHash=$RUN1_HASH HASHMAP_ORDER=$RUN1_ORDER"

# Check 2: SmokeTarget Run 2 (seed 7, fresh runDir)
echo "[check 2] SmokeTarget Run 2 (seed=7, determinism)..."
RUN2_DIR="$RUNS_DIR/run2"
run_agent_target "$RUN2_DIR" "smoke-run2" "run" 7 "smoke.SmokeTarget" "true" || {
  cat "$RUN2_DIR/output.log" >&2 || true
  fail "SmokeTarget Run 2 exited non-zero"
}
assert_log_clean "$RUN2_DIR/output.log" "SmokeTarget Run 2"
RUN2_RES="$RUN2_DIR/.worker_result.json"
[[ -f "$RUN2_RES" ]] || fail "Missing $RUN2_RES"
RUN2_STATUS="$(parse_worker_result "$RUN2_RES" status)"
RUN2_HASH="$(parse_worker_result "$RUN2_RES" eventHash)"
[[ "$RUN2_STATUS" == "pass" ]] || fail "SmokeTarget Run 2 status expected 'pass', got '$RUN2_STATUS'"
[[ "$RUN2_HASH" == "$RUN1_HASH" ]] || fail "Run 2 eventHash ($RUN2_HASH) != Run 1 ($RUN1_HASH)"
RUN2_ORDER="$(extract_hashmap_order "$RUN2_DIR/output.log")" || fail "Missing HASHMAP_ORDER in Run 2"
[[ "$RUN2_ORDER" == "$RUN1_ORDER" ]] || fail "Run 2 HASHMAP_ORDER ($RUN2_ORDER) != Run 1 ($RUN1_ORDER)"
echo "  pass: bit-identical eventHash and HASHMAP_ORDER"

# Check 3: Replay Run
echo "[check 3] SmokeTarget Replay Run..."
[[ -f "$RUN1_DIR/schedule.bin" ]] || fail "Missing $RUN1_DIR/schedule.bin"
[[ -f "$RUN1_DIR/events.jsonl" ]] || fail "Missing $RUN1_DIR/events.jsonl"
REPLAY_DIR="$RUNS_DIR/replay1"
run_agent_target "$REPLAY_DIR" "smoke-replay" "replay" 7 "smoke.SmokeTarget" "true" \
  "$RUN1_DIR/schedule.bin" "$RUN1_DIR/events.jsonl" || {
  cat "$REPLAY_DIR/output.log" >&2 || true
  fail "SmokeTarget Replay Run exited non-zero"
}
assert_log_clean "$REPLAY_DIR/output.log" "SmokeTarget Replay Run"
REPLAY_RES="$REPLAY_DIR/.worker_result.json"
[[ -f "$REPLAY_RES" ]] || fail "Missing $REPLAY_RES"
REPLAY_STATUS="$(parse_worker_result "$REPLAY_RES" status)"
REPLAY_HASH="$(parse_worker_result "$REPLAY_RES" eventHash)"
[[ "$REPLAY_STATUS" == "pass" ]] || fail "Replay status expected 'pass', got '$REPLAY_STATUS'"
[[ "$REPLAY_HASH" == "$RUN1_HASH" ]] || fail "Replay eventHash ($REPLAY_HASH) != Run 1 ($RUN1_HASH)"
echo "  pass: replay eventHash matched Run 1"

# Check 4: Collection shuffle diversity across seeds 1..12
echo "[check 4] Collection shuffle diversity (seeds 1..12)..."
ORDERS_FILE="$SMOKE_WORK_DIR/hashmap_orders.txt"
: > "$ORDERS_FILE"
for s in $(seq 1 12); do
  SHUF_DIR="$RUNS_DIR/shuffle-$s"
  run_agent_target "$SHUF_DIR" "shuffle-$s" "run" "$s" "smoke.SmokeTarget" "true" || {
    cat "$SHUF_DIR/output.log" >&2 || true
    fail "SmokeTarget shuffle seed $s exited non-zero"
  }
  assert_log_clean "$SHUF_DIR/output.log" "Shuffle seed $s"
  SHUF_STATUS="$(parse_worker_result "$SHUF_DIR/.worker_result.json" status)"
  [[ "$SHUF_STATUS" == "pass" ]] || fail "Shuffle seed $s status expected 'pass', got '$SHUF_STATUS'"
  extract_hashmap_order "$SHUF_DIR/output.log" >> "$ORDERS_FILE"
done
DISTINCT_ORDERS="$(sort -u "$ORDERS_FILE" | wc -l | tr -d ' ')"
if [[ "$DISTINCT_ORDERS" -lt 2 ]]; then
  cat "$ORDERS_FILE" >&2
  fail "Expected >= 2 distinct HASHMAP_ORDER strings across seeds 1..12, got $DISTINCT_ORDERS"
fi
echo "  pass: observed $DISTINCT_ORDERS distinct HASHMAP_ORDER permutations across seeds 1..12"

# Check 5: Race reproduction across seeds 1..32
echo "[check 5] RaceTarget race discovery & reproduction (seeds 1..32)..."
FAILING_SEED=""
FAILING_HASH=""
for s in $(seq 1 32); do
  RACE_DIR="$RUNS_DIR/race-$s"
  RACE_RC=0
  run_agent_target "$RACE_DIR" "race-$s" "run" "$s" "smoke.RaceTarget" "false" || RACE_RC=$?
  assert_log_clean "$RACE_DIR/output.log" "RaceTarget seed $s"
  RACE_RES="$RACE_DIR/.worker_result.json"
  [[ -f "$RACE_RES" ]] || fail "Missing $RACE_RES (rc=$RACE_RC)"
  RACE_STATUS="$(parse_worker_result "$RACE_RES" status)"
  if [[ "$RACE_STATUS" == "fail" ]]; then
    FAILING_SEED="$s"
    FAILING_HASH="$(parse_worker_result "$RACE_RES" eventHash)"
    break
  fi
done
[[ -n "$FAILING_SEED" ]] || fail "No failing seed found for RaceTarget across seeds 1..32"
[[ -n "$FAILING_HASH" ]] || fail "Failing RaceTarget run had empty eventHash"

REPRO_DIR="$RUNS_DIR/race-repro"
REPRO_RC=0
run_agent_target "$REPRO_DIR" "race-repro" "run" "$FAILING_SEED" "smoke.RaceTarget" "false" || REPRO_RC=$?
assert_log_clean "$REPRO_DIR/output.log" "RaceTarget repro seed $FAILING_SEED"
REPRO_RES="$REPRO_DIR/.worker_result.json"
[[ -f "$REPRO_RES" ]] || fail "Missing $REPRO_RES (rc=$REPRO_RC)"
REPRO_STATUS="$(parse_worker_result "$REPRO_RES" status)"
REPRO_HASH="$(parse_worker_result "$REPRO_RES" eventHash)"
[[ "$REPRO_STATUS" == "fail" ]] || fail "RaceTarget repro expected 'fail', got '$REPRO_STATUS'"
[[ "$REPRO_HASH" == "$FAILING_HASH" ]] || fail "RaceTarget repro eventHash ($REPRO_HASH) != original ($FAILING_HASH)"
echo "  pass: seed=$FAILING_SEED reproduced status=fail and identical eventHash=$FAILING_HASH"

# Check 6: Java 11+ features (if MAJOR >= 11)
if [[ "$MAJOR" -ge 11 ]]; then
  echo "[check 6] Java11PlusSmokeTarget (seed=11, 2 runs)..."
  J11_DIR1="$RUNS_DIR/j11-1"
  J11_DIR2="$RUNS_DIR/j11-2"
  run_agent_target "$J11_DIR1" "j11-1" "run" 11 "smoke.Java11PlusSmokeTarget" "true" || {
    cat "$J11_DIR1/output.log" >&2 || true
    fail "Java11PlusSmokeTarget run 1 exited non-zero"
  }
  assert_log_clean "$J11_DIR1/output.log" "Java11PlusSmokeTarget run 1"
  J11_STATUS1="$(parse_worker_result "$J11_DIR1/.worker_result.json" status)"
  J11_HASH1="$(parse_worker_result "$J11_DIR1/.worker_result.json" eventHash)"
  [[ "$J11_STATUS1" == "pass" ]] || fail "Java11PlusSmokeTarget run 1 status expected 'pass', got '$J11_STATUS1'"

  run_agent_target "$J11_DIR2" "j11-2" "run" 11 "smoke.Java11PlusSmokeTarget" "true" || {
    cat "$J11_DIR2/output.log" >&2 || true
    fail "Java11PlusSmokeTarget run 2 exited non-zero"
  }
  assert_log_clean "$J11_DIR2/output.log" "Java11PlusSmokeTarget run 2"
  J11_STATUS2="$(parse_worker_result "$J11_DIR2/.worker_result.json" status)"
  J11_HASH2="$(parse_worker_result "$J11_DIR2/.worker_result.json" eventHash)"
  [[ "$J11_STATUS2" == "pass" ]] || fail "Java11PlusSmokeTarget run 2 status expected 'pass', got '$J11_STATUS2'"
  [[ "$J11_HASH1" == "$J11_HASH2" ]] || fail "Java11PlusSmokeTarget eventHash mismatch ($J11_HASH1 != $J11_HASH2)"
  echo "  pass: eventHash=$J11_HASH1"
fi

# Check 7: Java 21+ features (if MAJOR >= 21)
if [[ "$MAJOR" -ge 21 ]]; then
  echo "[check 7] Java21PlusSmokeTarget (seed=19, 2 runs)..."
  J21_DIR1="$RUNS_DIR/j21-1"
  J21_DIR2="$RUNS_DIR/j21-2"
  run_agent_target "$J21_DIR1" "j21-1" "run" 19 "smoke.Java21PlusSmokeTarget" "true" || {
    cat "$J21_DIR1/output.log" >&2 || true
    fail "Java21PlusSmokeTarget run 1 exited non-zero"
  }
  assert_log_clean "$J21_DIR1/output.log" "Java21PlusSmokeTarget run 1"
  J21_STATUS1="$(parse_worker_result "$J21_DIR1/.worker_result.json" status)"
  J21_HASH1="$(parse_worker_result "$J21_DIR1/.worker_result.json" eventHash)"
  [[ "$J21_STATUS1" == "pass" ]] || fail "Java21PlusSmokeTarget run 1 status expected 'pass', got '$J21_STATUS1'"

  run_agent_target "$J21_DIR2" "j21-2" "run" 19 "smoke.Java21PlusSmokeTarget" "true" || {
    cat "$J21_DIR2/output.log" >&2 || true
    fail "Java21PlusSmokeTarget run 2 exited non-zero"
  }
  assert_log_clean "$J21_DIR2/output.log" "Java21PlusSmokeTarget run 2"
  J21_STATUS2="$(parse_worker_result "$J21_DIR2/.worker_result.json" status)"
  J21_HASH2="$(parse_worker_result "$J21_DIR2/.worker_result.json" eventHash)"
  [[ "$J21_STATUS2" == "pass" ]] || fail "Java21PlusSmokeTarget run 2 status expected 'pass', got '$J21_STATUS2'"
  [[ "$J21_HASH1" == "$J21_HASH2" ]] || fail "Java21PlusSmokeTarget eventHash mismatch ($J21_HASH1 != $J21_HASH2)"
  echo "  pass: eventHash=$J21_HASH1"
fi

# Check 8: rewind-io-tracer.jar check on EVERY JDK
echo "[check 8] rewind-io-tracer.jar FileSystemProvider check..."
INPUT_FILE="$WORK_IO_DIR/tracer-input.txt"
printf 'rewind-multi-jdk-io-tracer-smoke\n' > "$INPUT_FILE"
IO_MANIFEST="$SMOKE_WORK_DIR/io-manifest.json"
rm -f "$IO_MANIFEST" "$SMOKE_WORK_DIR"/io-manifest-pid*.json "$SMOKE_WORK_DIR"/io-manifest.*.json

"$JAVA_BIN" \
  -Xbootclasspath/a:"$TRACER_JAR" \
  -Djava.nio.file.spi.DefaultFileSystemProvider=dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider \
  -Drewind.taskIoManifest="$IO_MANIFEST" \
  -Drewind.taskIoTaskPath=:multiJdkSmoke \
  -cp "$CLASSES_DIR" \
  smoke.IoSmokeTarget "$INPUT_FILE"

RESOLVED_IO_MANIFEST="$IO_MANIFEST"
if [[ ! -f "$RESOLVED_IO_MANIFEST" ]]; then
  for cand in "$SMOKE_WORK_DIR"/io-manifest-pid*.json "$SMOKE_WORK_DIR"/io-manifest.*.json; do
    if [[ -f "$cand" ]]; then
      RESOLVED_IO_MANIFEST="$cand"
      break
    fi
  done
fi
[[ -f "$RESOLVED_IO_MANIFEST" ]] || fail "Missing IO manifest: $IO_MANIFEST (or per-PID sibling)"
python3 - "$RESOLVED_IO_MANIFEST" "$INPUT_FILE" <<'PY'
import json, os, sys
manifest_path, input_file = sys.argv[1], sys.argv[2]
with open(manifest_path, "r", encoding="utf-8") as f:
    data = json.load(f)
if data.get("taskPath") != ":multiJdkSmoke":
    raise SystemExit(f"Expected taskPath ':multiJdkSmoke', got {data.get('taskPath')!r}")
reads = data.get("readFiles")
if not isinstance(reads, list):
    raise SystemExit(f"Expected readFiles list, got {type(reads)}")
candidates = {
    os.path.abspath(input_file),
    os.path.realpath(input_file),
    os.path.normpath(input_file),
}
if not any(c in reads for c in candidates):
    raise SystemExit(f"Expected {candidates} in readFiles: {reads}")
PY
echo "  pass: io-manifest.json validated for :multiJdkSmoke"

# Check 9: differential semantics fixtures (same convention as SemanticsDifferentialTest):
# the "SEMDIFF " stdout lines with no agent must equal those with -javaagent only and under RewindRunner.
semdiff_directive() {
  local src="$1"
  local key="$2"
  local default="$3"
  python3 - "$src" "$key" "$default" <<'PY'
import re, sys
src, key, default = sys.argv[1:4]
val = default
with open(src, "r", encoding="utf-8") as f:
    for line in f:
        m = re.match(r"^\s*//\s*semdiff-([a-z-]+)\s*:\s*(.*?)\s*$", line)
        if not m:
            continue
        if m.group(1) not in ("min-jdk", "modes", "hidden"):
            sys.exit("unknown directive semdiff-%s in %s" % (m.group(1), src))
        if m.group(1) == key:
            val = m.group(2)
print(val.replace(",", " "))
PY
}

semdiff_exec() {
  # semdiff_exec <stdout-file> <stderr-file> <cmd...>: 60 s wall-clock limit, exit 124 on timeout.
  python3 - "$@" <<'PY'
import os, subprocess, sys
out_path, err_path, cmd = sys.argv[1], sys.argv[2], sys.argv[3:]
with open(out_path, "wb") as out, open(err_path, "wb") as err:
    p = subprocess.Popen(cmd, stdout=out, stderr=err, stdin=subprocess.DEVNULL)
    try:
        sys.exit(p.wait(timeout=60))
    except subprocess.TimeoutExpired:
        p.kill()
        p.wait()
        err.write(b"\n[semdiff] TIMEOUT after 60 s\n")
        sys.exit(124)
PY
}

semdiff_fail() {
  local label="$1"
  local out_file="$2"
  local err_file="$3"
  {
    echo "--- last 40 lines of stdout ($label) ---"
    tail -n 40 "$out_file" || true
    echo "--- last 40 lines of stderr ($label) ---"
    tail -n 40 "$err_file" || true
  } >&2
}

if [[ ! -d "$SEMDIFF_DIR" ]]; then
  echo "[check 9] SKIP: semdiff fixture directory not found: $SEMDIFF_DIR (set --semdiff-dir / SEMDIFF_DIR)"
else
  SEMDIFF_DIR="$(abs_path "$SEMDIFF_DIR")"
  echo "[check 9] Differential semantics fixtures from $SEMDIFF_DIR (JDK $MAJOR)..."
  SEMDIFF_WORK="$SMOKE_WORK_DIR/semdiff"
  SEMDIFF_RUNS=0
  for fx_src in "$SEMDIFF_DIR"/*.java; do
    [[ -f "$fx_src" ]] || continue
    fx_name="$(basename "$fx_src" .java)"
    fx_min="$(semdiff_directive "$fx_src" min-jdk 8)" || fail "semdiff $fx_name: bad directive"
    fx_modes="$(semdiff_directive "$fx_src" modes "inactive,active")" || fail "semdiff $fx_name: bad directive"
    fx_hidden="$(semdiff_directive "$fx_src" hidden "")" || fail "semdiff $fx_name: bad directive"
    if [[ "$MAJOR" -lt "$fx_min" ]]; then
      echo "  skip: $fx_name needs JDK >= $fx_min"
      continue
    fi
    fx_dir="$SEMDIFF_WORK/$fx_name"
    mkdir -p "$fx_dir/src" "$fx_dir/classes" "$fx_dir/hidden"
    cp "$fx_src" "$fx_dir/src/$fx_name.java"
    "$JAVAC_BIN" -nowarn -encoding UTF-8 -d "$fx_dir/classes" "$fx_dir/src/$fx_name.java" \
      || fail "semdiff $fx_name: javac failed"
    if [[ -n "$fx_hidden" ]]; then
      [[ -d "$SEMDIFF_DIR/$fx_hidden" ]] || fail "semdiff $fx_name: hidden dir $SEMDIFF_DIR/$fx_hidden not found"
      "$JAVAC_BIN" -nowarn -encoding UTF-8 -cp "$fx_dir/classes" -d "$fx_dir/hidden" "$SEMDIFF_DIR/$fx_hidden"/*.java \
        || fail "semdiff $fx_name: javac failed for $fx_hidden"
    fi

    NONE_RC=0
    REWIND_HOME="$REWIND_HOME_DIR" semdiff_exec "$fx_dir/none.out" "$fx_dir/none.err" \
      "$JAVA_BIN" -Dsemdiff.hidden="$fx_dir/hidden" -cp "$fx_dir/classes" "$fx_name" || NONE_RC=$?
    grep '^SEMDIFF ' "$fx_dir/none.out" > "$fx_dir/none.lines" || true
    if [[ "$NONE_RC" -ne 0 || ! -s "$fx_dir/none.lines" ]]; then
      semdiff_fail "$fx_name none" "$fx_dir/none.out" "$fx_dir/none.err"
      fail "semdiff fixture $fx_name is broken: the no-agent run must exit 0 and print 'SEMDIFF ' lines (rc=$NONE_RC)"
    fi

    for mode in $fx_modes; do
      out="$fx_dir/$mode.out"
      err="$fx_dir/$mode.err"
      MODE_RC=0
      case "$mode" in
        inactive)
          REWIND_HOME="$REWIND_HOME_DIR" semdiff_exec "$out" "$err" \
            "$JAVA_BIN" -javaagent:"$AGENT_JAR" -Dsemdiff.hidden="$fx_dir/hidden" -cp "$fx_dir/classes" "$fx_name" \
            || MODE_RC=$?
          ;;
        profile)
          # Tier2 sync-sketch agent attached as RewindProfileBuildService.buildProfileJvmArgs does (observation only).
          mkdir -p "$fx_dir/profile-out"
          REWIND_HOME="$REWIND_HOME_DIR" semdiff_exec "$out" "$err" \
            "$JAVA_BIN" -javaagent:"$AGENT_JAR"=mode=profile,tier=tier2 \
            -Drewind.sketchOut="$fx_dir/profile-out/tier2-sketch.json" -Drewind.profile=tier2 \
            -Drewind.eventsOut="$fx_dir/profile-out/events.jsonl" \
            -Dsemdiff.hidden="$fx_dir/hidden" -cp "$fx_dir/classes" "$fx_name" || MODE_RC=$?
          ;;
        active|active-stale|active-race)
          run_dir="$fx_dir/run-$mode"
          mkdir -p "$run_dir"
          write_config_json "$fx_dir/$mode.json" "semdiff-$fx_name-$mode" "$run_dir" "run" 7 "$fx_name"
          python3 - "$fx_dir/$mode.json" "$mode" <<'PY'
import json, sys
path, mode = sys.argv[1], sys.argv[2]
with open(path, "r", encoding="utf-8") as f:
    cfg = json.load(f)
if mode == "active-stale":
    cfg["staleReads"] = True
elif mode == "active-race":
    cfg["detectRaces"] = True
with open(path, "w", encoding="utf-8") as f:
    json.dump(cfg, f, indent=2)
PY
          REWIND_HOME="$REWIND_HOME_DIR" semdiff_exec "$out" "$err" \
            "$JAVA_BIN" -javaagent:"$AGENT_JAR" -Dsemdiff.hidden="$fx_dir/hidden" -cp "$fx_dir/classes" \
            dev.rewind.agent.RewindRunner --config "$fx_dir/$mode.json" || MODE_RC=$?
          ;;
        *)
          fail "semdiff $fx_name: unknown mode '$mode' (allowed: inactive active active-stale active-race profile)"
          ;;
      esac
      [[ "$MODE_RC" -ne 124 ]] || { semdiff_fail "$fx_name $mode" "$out" "$err"; fail "semdiff $fx_name $mode timed out"; }
      grep '^SEMDIFF ' "$out" > "$fx_dir/$mode.lines" || true
      if ! cmp -s "$fx_dir/none.lines" "$fx_dir/$mode.lines"; then
        echo "semdiff $fx_name jdk$MAJOR $mode DIFF"
        diff -u "$fx_dir/none.lines" "$fx_dir/$mode.lines" >&2 || true
        semdiff_fail "$fx_name $mode" "$out" "$err"
        fail "semdiff $fx_name ($mode, JDK $MAJOR): SEMDIFF lines differ from the no-agent run"
      fi
      if [[ ( "$mode" == "inactive" || "$mode" == "profile" ) && "$MODE_RC" -ne "$NONE_RC" ]]; then
        semdiff_fail "$fx_name $mode" "$out" "$err"
        fail "semdiff $fx_name ($mode, JDK $MAJOR): exit code $MODE_RC != no-agent exit code $NONE_RC"
      fi
      if [[ "$mode" != "inactive" && "$mode" != "profile" ]]; then
        [[ -f "$run_dir/.worker_result.json" ]] || { semdiff_fail "$fx_name $mode" "$out" "$err"; fail "semdiff $fx_name $mode: missing $run_dir/.worker_result.json"; }
        SD_STATUS="$(parse_worker_result "$run_dir/.worker_result.json" status)"
        if [[ "$SD_STATUS" != "pass" ]]; then
          semdiff_fail "$fx_name $mode" "$out" "$err"
          fail "semdiff $fx_name ($mode, JDK $MAJOR): worker status '$SD_STATUS' (expected pass)"
        fi
      fi
      for pattern in VerifyError NoSuchMethodError ClassFormatError IncompatibleClassChangeError \
        "[rewind-agent] Warning: failed to transform"; do
        if grep -Fqs -- "$pattern" "$out" "$err" && ! grep -Fqs -- "$pattern" "$fx_dir/none.out" "$fx_dir/none.err"; then
          semdiff_fail "$fx_name $mode" "$out" "$err"
          fail "semdiff $fx_name ($mode, JDK $MAJOR): output contained '$pattern'"
        fi
      done
      echo "semdiff $fx_name jdk$MAJOR $mode SAME"
      SEMDIFF_RUNS=$((SEMDIFF_RUNS + 1))
    done
  done
  echo "  pass: $SEMDIFF_RUNS semdiff fixture x mode runs matched the no-agent run"
fi
echo "=== ALL MULTI-JDK SMOKE CHECKS PASSED (JDK $MAJOR) ==="
