#!/usr/bin/env bash
# Fresh-HOME install smoke test for install.sh.
#
# Usage: scripts/install_smoke_test.sh [WORK_DIR]
#
# Installs Rewind with HOME, REWIND_HOME and REWIND_BIN_DIR inside WORK_DIR
# (default: a new `mktemp -d`, removed afterwards unless REWIND_SMOKE_KEEP=1),
# then, from an unrelated empty directory with PATH limited to the install bin
# dir plus system dirs, checks that the installed tools work. Prints one
# PASS/FAIL/SKIP line per assertion; exits non-zero if any assertion fails.
#
# Environment:
#   REWIND_INSTALL_PROFILE  passed to install.sh (default here: dev)
#   REWIND_SMOKE_SKIP_INSTALL=1  reuse an install already in WORK_DIR
#   REWIND_SMOKE_INSTALL_SH  installer to run (default: <repo>/install.sh)
#   REWIND_SMOKE_ARCHIVE    test a release tarball (bin/ lib/ gradle/ python/)
#                           instead: bin/ -> ~/.local/bin, the rest -> ~/.rewind
#   REWIND_SMOKE_PYTHON     CPython >= 3.12 for the rewindpy check (else
#                           python3.13/python3.12 on PATH, else `uv python find`)
#   REWIND_SMOKE_KEEP=1     keep a mktemp'd WORK_DIR
#
# Toolchains and dependency caches (CARGO_HOME, RUSTUP_HOME, GRADLE_USER_HOME,
# JAVA_HOME) keep pointing at the caller's real ones; all Rewind state goes to
# WORK_DIR. Bash 3.2 compatible.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALL_SH="${REWIND_SMOKE_INSTALL_SH:-$REPO_ROOT/install.sh}"
MARKER=".rewind-install-smoke"

CREATED_WORK=false
if [[ $# -ge 1 && -n "$1" ]]; then
  WORK="$1"
  mkdir -p "$WORK"
  WORK="$(cd "$WORK" && pwd)"
  if [[ -n "$(ls -A "$WORK")" && ! -f "$WORK/$MARKER" ]]; then
    echo "Refusing to use non-empty $WORK (no $MARKER marker from a previous smoke run)" >&2
    exit 2
  fi
  if [[ "${REWIND_SMOKE_SKIP_INSTALL:-0}" != "1" ]]; then
    # Only ever wipes a directory this script created before (marker present).
    find "$WORK" -mindepth 1 -maxdepth 1 ! -name "$MARKER" -exec rm -rf {} +
  fi
else
  WORK="$(mktemp -d)"
  WORK="$(cd "$WORK" && pwd)"
  CREATED_WORK=true
fi
touch "$WORK/$MARKER"

REAL_HOME="$HOME"
export CARGO_HOME="${CARGO_HOME:-$REAL_HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$REAL_HOME/.rustup}"
export GRADLE_USER_HOME="${GRADLE_USER_HOME:-$REAL_HOME/.gradle}"
if [[ -z "${JAVA_HOME:-}" ]]; then
  if [[ -x /usr/libexec/java_home ]]; then
    JAVA_HOME="$(/usr/libexec/java_home 2>/dev/null || true)"
  elif command -v javac >/dev/null 2>&1; then
    JAVA_HOME="$(cd "$(dirname "$(readlink -f "$(command -v javac)")")/.." && pwd)"
  fi
fi
export JAVA_HOME="${JAVA_HOME:-}"

SMOKE_PY="${REWIND_SMOKE_PYTHON:-}"
if [[ -z "$SMOKE_PY" ]]; then
  for cand in python3.13 python3.12; do
    if command -v "$cand" >/dev/null 2>&1; then
      SMOKE_PY="$(command -v "$cand")"
      break
    fi
  done
fi
if [[ -z "$SMOKE_PY" ]] && command -v uv >/dev/null 2>&1; then
  # Prefer the versions rewindpy is documented for (3.12/3.13) over newer ones.
  for ver in 3.13 3.12 '>=3.12'; do
    SMOKE_PY="$(uv --no-cache python find "$ver" 2>/dev/null || true)"
    [[ -n "$SMOKE_PY" ]] && break
  done
fi

H="$WORK/home"
RH="$H/.rewind"
BIN="$H/.local/bin"
PROJ="$WORK/unrelated-project"
LOGS="$WORK/logs"
mkdir -p "$H" "$PROJ" "$LOGS" "$WORK/tmp"

START_STAMP="$WORK/.start-stamp"
touch "$START_STAMP"

FAILS=0
PASSES=0
SKIPS=0
pass() { echo "PASS $*"; PASSES=$((PASSES + 1)); }
fail() { echo "FAIL $*"; FAILS=$((FAILS + 1)); }
skip() { echo "SKIP $*"; SKIPS=$((SKIPS + 1)); }

SYS_PATH="/usr/bin:/bin:/usr/sbin:/sbin"
CLEAN_PATH="$BIN:$SYS_PATH"
if [[ -n "$JAVA_HOME" ]]; then
  CLEAN_PATH="$BIN:$JAVA_HOME/bin:$SYS_PATH"
fi

# `clean SECS CMD...`: run CMD as a fresh user would, from an unrelated directory
# (CLEAN_CWD, default the empty project dir) with only HOME/PATH/TMPDIR/JAVA_HOME
# set (no REWIND_*, no PYTHONPATH), under a wall-clock cap (perl alarm; macOS has
# no coreutils `timeout`).
CLEAN_CWD=""
clean() {
  local secs="$1"
  shift
  (cd "${CLEAN_CWD:-$PROJ}" && env -i HOME="$H" PATH="$CLEAN_PATH" TMPDIR="$WORK/tmp" \
    JAVA_HOME="$JAVA_HOME" LANG="${LANG:-C}" \
    /usr/bin/perl -e 'alarm shift; exec @ARGV or die "exec failed: $!"' "$secs" "$@")
}

echo "== Rewind install smoke test"
echo "   work dir: $WORK"
echo "   installer: $INSTALL_SH (profile=${REWIND_INSTALL_PROFILE:-dev})"

# 1. Install into the fresh HOME.
ARCHIVE="${REWIND_SMOKE_ARCHIVE:-}"
if [[ "${REWIND_SMOKE_SKIP_INSTALL:-0}" == "1" ]]; then
  skip "install.sh run (REWIND_SMOKE_SKIP_INSTALL=1; reusing $H)"
elif [[ -n "$ARCHIVE" ]]; then
  # Release-archive variant: bin/ -> ~/.local/bin, everything else -> ~/.rewind.
  mkdir -p "$BIN" "$RH" "$WORK/archive"
  if tar -C "$WORK/archive" -xzf "$ARCHIVE" && [[ -d "$WORK/archive/bin" ]]; then
    cp "$WORK/archive/bin/"* "$BIN/"
    for d in "$WORK/archive/"*; do
      [[ "$(basename "$d")" == "bin" ]] || cp -R "$d" "$RH/"
    done
    pass "release archive $ARCHIVE unpacked into the fresh HOME"
  else
    fail "could not unpack $ARCHIVE (or it has no bin/)"
  fi
else
  if HOME="$H" REWIND_HOME="$RH" REWIND_BIN_DIR="$BIN" TMPDIR="$WORK/tmp" \
     REWIND_INSTALL_PROFILE="${REWIND_INSTALL_PROFILE:-dev}" \
     bash "$INSTALL_SH" >"$LOGS/install.log" 2>&1; then
    pass "install.sh exits 0 (log: $LOGS/install.log)"
  else
    fail "install.sh exited non-zero (tail of $LOGS/install.log below)"
    tail -n 20 "$LOGS/install.log" | sed 's/^/     | /'
  fi
fi

# 2. All four binaries are installed and answer --version / --help.
for b in rewind rewindjvm rewindpy; do
  if [[ -x "$BIN/$b" ]]; then
    pass "$b installed at $BIN/$b"
  else
    fail "$b missing from $BIN"
    continue
  fi
  if v="$(clean 30 "$b" --version 2>&1)"; then
    pass "$b --version: $v"
  else
    fail "$b --version failed: $v"
  fi
  if clean 30 "$b" --help >"$LOGS/$b-help.txt" 2>&1; then
    pass "$b --help exits 0"
  else
    fail "$b --help failed (see $LOGS/$b-help.txt)"
  fi
done
if [[ -x "$BIN/rewind-mcp" ]]; then
  pass "rewind-mcp installed at $BIN/rewind-mcp"
else
  fail "rewind-mcp missing from $BIN"
fi
if clean 30 sh -c 'command -v rewind' 2>/dev/null | grep -qx "$BIN/rewind"; then
  pass "rewind resolves on the clean PATH to $BIN/rewind"
else
  fail "rewind does not resolve to $BIN/rewind on PATH=$CLEAN_PATH"
fi

# 3. `rewind --help` lists the subcommands.
missing_cmds=""
for sub in check replay where repro triage diagnose check-build install-gradle; do
  grep -Eq "^  $sub( |$)" "$LOGS/rewind-help.txt" 2>/dev/null || missing_cmds="$missing_cmds $sub"
done
if [[ -z "$missing_cmds" ]]; then
  pass "rewind --help lists subcommands (check, replay, where, repro, triage, diagnose, check-build, install-gradle)"
else
  fail "rewind --help is missing subcommands:$missing_cmds"
fi

# 4. Installed layout under REWIND_HOME.
for f in lib/rewind-agent-all.jar lib/rewind-gradle-plugin.jar lib/rewind-diagnose-plugin.jar \
         gradle/rewind-init.gradle.kts gradle/rewind-diagnose-init.gradle.kts \
         gradle/rewind-profile-init.gradle.kts python/src/rewindpy/worker.py; do
  if [[ -s "$RH/$f" ]]; then
    pass "installed $RH/$f"
  else
    fail "missing or empty $RH/$f"
  fi
done
if [[ -z "$ARCHIVE" ]]; then
  if clean 30 bash -c '. "$HOME/.rewind/env.sh" && command -v rewind-mcp' 2>/dev/null | grep -qx "$BIN/rewind-mcp"; then
    pass "sourcing $RH/env.sh puts $BIN on PATH"
  else
    fail "sourcing $RH/env.sh does not expose $BIN/rewind-mcp"
  fi
fi

# 5. `rewind install-gradle` writes its init scripts and the embedded jars.
IG="$WORK/install-gradle-out"
if clean 60 rewind install-gradle --dir "$IG" >"$LOGS/install-gradle.log" 2>&1; then
  pass "rewind install-gradle --dir <tmp> exits 0"
  ig_ok=true
  for s in rewind-init.gradle.kts rewind-diagnose-init.gradle.kts rewind-profile-init.gradle.kts; do
    [[ -s "$IG/gradle/$s" ]] || { ig_ok=false; fail "install-gradle did not write gradle/$s"; }
  done
  for j in rewind-agent-all.jar rewind-gradle-plugin.jar rewind-diagnose-plugin.jar; do
    if ! cmp -s "$IG/lib/$j" "$RH/lib/$j"; then
      ig_ok=false
      fail "install-gradle lib/$j is missing or differs from $RH/lib/$j"
    fi
  done
  $ig_ok && pass "install-gradle wrote 3 init scripts and 3 jars identical to the installed ones"
else
  fail "rewind install-gradle failed (see $LOGS/install-gradle.log)"
fi

# 6. The JVM agent resolves on a clean host: 1 seed of a trivial 2-thread main.
if [[ -n "$JAVA_HOME" && -x "$JAVA_HOME/bin/javac" ]]; then
  JDIR="$PROJ/jvm"
  mkdir -p "$JDIR/classes"
  cat >"$JDIR/Smoke.java" <<'EOF'
public class Smoke {
  public static void main(String[] args) throws Exception {
    final int[] c = {0};
    Thread t = new Thread(() -> { synchronized (c) { c[0]++; } });
    t.start();
    synchronized (c) { c[0]++; }
    t.join();
    if (c[0] != 2) throw new AssertionError("count " + c[0]);
  }
}
EOF
  if "$JAVA_HOME/bin/javac" -d "$JDIR/classes" "$JDIR/Smoke.java" >"$LOGS/javac.log" 2>&1; then
    if clean 300 rewind check --runtime jvm --cp "$JDIR/classes" --seeds 1 --jobs 1 \
         --no-warm-pool --no-cache --no-analyze --store "$WORK/store-jvm" --json -- Smoke \
         >"$LOGS/check-jvm.json" 2>"$LOGS/check-jvm.err"; then
      pass "rewind check --runtime jvm (1 seed, trivial main) passes on the clean host"
    else
      fail "rewind check --runtime jvm failed (see $LOGS/check-jvm.json / .err)"
      tail -n 5 "$LOGS/check-jvm.err" | sed 's/^/     | /'
    fi
    if ls "$RH/cache/agent/"rewind-agent-all-*.jar >/dev/null 2>&1; then
      pass "agent jar came from the binary's embedded copy ($RH/cache/agent/)"
    else
      fail "no embedded agent jar extracted under $RH/cache/agent/ (binary embeds no agent?)"
    fi
  else
    fail "javac could not compile the JVM fixture (see $LOGS/javac.log)"
  fi
else
  skip "JVM agent check (no javac under JAVA_HOME=$JAVA_HOME)"
fi

# 7. The Python runtime is found the way rewindpy resolves it (no PYTHONPATH,
#    interpreter without rewindpy installed, project unrelated to the checkout).
if [[ -n "$SMOKE_PY" && -x "$SMOKE_PY" ]]; then
  if "$SMOKE_PY" -I -c 'import rewindpy' >/dev/null 2>&1; then
    skip "rewindpy resolution check ($SMOKE_PY already imports rewindpy, so the fallback is not exercised)"
  else
    PDIR="$PROJ/py"
    mkdir -p "$PDIR"
    cat >"$PDIR/smoke_counter.py" <<'EOF'
import threading

lock = threading.Lock()
count = 0


def bump():
    global count
    with lock:
        count += 1


threads = [threading.Thread(target=bump) for _ in range(2)]
for t in threads:
    t.start()
for t in threads:
    t.join()
assert count == 2, count
EOF
    if CLEAN_CWD="$PDIR" clean 300 rewind check --runtime python --python "$SMOKE_PY" \
          --runner script --seeds 1 --jobs 1 --no-cache --store "$WORK/store-py" --json \
          -- smoke_counter.py >"$LOGS/check-py.json" 2>"$LOGS/check-py.err"; then
      pass "rewind check --runtime python (1 seed) imports the installed rewindpy runtime"
    else
      fail "rewind check --runtime python failed (see $LOGS/check-py.json / .err)"
      tail -n 5 "$LOGS/check-py.err" | sed 's/^/     | /'
    fi
  fi
else
  skip "rewindpy resolution check (no CPython >= 3.12 found; set REWIND_SMOKE_PYTHON)"
fi

# 8. rewind-mcp answers initialize + tools/list, and a CLI-backed tool finds `rewind`.
# audit-bytecode refuses a classpath with no classes, so give it real ones: the JVM
# fixture compiled above, else the installed agent jar.
MCP_CP="$RH/lib/rewind-agent-all.jar"
if [[ -f "$PROJ/jvm/classes/Smoke.class" ]]; then
  MCP_CP="$PROJ/jvm/classes"
fi
MCP_IN="$WORK/mcp-in.jsonl"
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"install-smoke","version":"0"}}}'
  echo '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  echo '{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
  echo "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"rewind_audit_bytecode\",\"arguments\":{\"classpath\":[\"$MCP_CP\"],\"working_dir\":\"$PROJ\"}}}"
} >"$MCP_IN"
if clean 60 rewind-mcp <"$MCP_IN" >"$LOGS/mcp.out" 2>"$LOGS/mcp.err"; then
  :
fi
if grep '"id":1,' "$LOGS/mcp.out" | grep -q '"serverInfo"'; then
  pass "rewind-mcp initialize: $(grep -o '"serverInfo":{[^}]*}' "$LOGS/mcp.out" | head -n 1)"
else
  fail "rewind-mcp did not answer initialize (see $LOGS/mcp.out / .err)"
fi
ntools="$(grep '"id":2,' "$LOGS/mcp.out" | grep -o '"name":"rewind_[a-z_]*"' | sort -u | wc -l | tr -d ' ')"
if [[ "${ntools:-0}" -ge 24 ]] && grep '"id":2,' "$LOGS/mcp.out" | grep -q '"name":"rewind_check"'; then
  pass "rewind-mcp tools/list returns $ntools tools including rewind_check"
else
  fail "rewind-mcp tools/list returned ${ntools:-0} tools (expected >= 24)"
fi
call_line="$(grep '"id":3,' "$LOGS/mcp.out" || true)"
if printf '%s' "$call_line" | grep -q 'classesScanned' && ! printf '%s' "$call_line" | grep -q '"isError":true'; then
  pass "rewind-mcp tools/call rewind_audit_bytecode ran the installed rewind CLI"
else
  fail "rewind-mcp tools/call rewind_audit_bytecode failed: $(printf '%s' "$call_line" | cut -c1-300)"
fi

# 9. Nothing written to the real HOME's Rewind install locations.
leaked=""
for p in "$REAL_HOME/.rewind/lib" "$REAL_HOME/.rewind/gradle" "$REAL_HOME/.rewind/python" \
         "$REAL_HOME/.rewind/env.sh" "$REAL_HOME/.local/bin/rewind" "$REAL_HOME/.local/bin/rewindjvm" \
         "$REAL_HOME/.local/bin/rewindpy" "$REAL_HOME/.local/bin/rewind-mcp"; do
  if [[ -e "$p" ]] && [[ -n "$(find "$p" -newer "$START_STAMP" -print 2>/dev/null | head -n 1)" ]]; then
    leaked="$leaked $p"
  fi
done
if [[ -z "$leaked" ]]; then
  pass "no writes to the real HOME's Rewind install paths"
else
  fail "files modified outside $WORK during the test:$leaked"
fi

echo "== $PASSES passed, $FAILS failed, $SKIPS skipped (work dir: $WORK)"
if $CREATED_WORK && [[ "${REWIND_SMOKE_KEEP:-0}" != "1" ]]; then
  rm -rf "$WORK"
fi
[[ "$FAILS" -eq 0 ]]
