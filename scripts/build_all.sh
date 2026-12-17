#!/usr/bin/env bash
set -euo pipefail

CALLER_PWD="$(pwd -P)"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"

BUILD_MODE="${REWIND_BUILD_MODE:-local}"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --bazel)
      BUILD_MODE="bazel"
      shift
      ;;
    --local)
      BUILD_MODE="local"
      shift
      ;;
    -h|--help)
      echo "Usage: $0 [--bazel|--local]"
      echo "  --bazel  Build hermetically via Bazel (or set REWIND_BUILD_MODE=bazel)"
      echo "  --local  Build via local Gradle + Cargo (default)"
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      echo "Usage: $0 [--bazel|--local]" >&2
      exit 2
      ;;
  esac
done

case "$BUILD_MODE" in
  bazel|local) ;;
  *)
    echo "Unsupported REWIND_BUILD_MODE='$BUILD_MODE' (expected 'local' or 'bazel')" >&2
    exit 2
    ;;
esac

resolve_tmp_base() {
  local raw="${TMPDIR:-/tmp}"
  if [[ -z "$raw" ]]; then
    raw="/tmp"
  fi
  case "$raw" in
    /*) ;;
    *)
      if [[ "$CALLER_PWD" == "/" ]]; then
        raw="/$raw"
      else
        raw="$CALLER_PWD/$raw"
      fi
      ;;
  esac
  if [[ ! -d "$raw" ]]; then
    mkdir -p "$raw"
  fi
  local phys
  phys="$(cd "$raw" 2>/dev/null && pwd -P)" || {
    echo "Error: cannot resolve TMPDIR '$raw' to a physical directory" >&2
    exit 1
  }
  if [[ "$phys" != "/" ]]; then
    phys="${phys%/}"
  fi
  printf '%s\n' "$phys"
}

ABS_TMP_BASE="$(resolve_tmp_base)"
export TMPDIR="$ABS_TMP_BASE"
ABS_TMP_PREFIX="$ABS_TMP_BASE"
[[ "$ABS_TMP_PREFIX" == "/" ]] && ABS_TMP_PREFIX=""

echo "==> Verifying plugin skill/agent parity..."
"$REPO_ROOT/scripts/sync_plugin_assets.sh" --check

if [[ "$BUILD_MODE" == "bazel" ]]; then
  echo "==> Building all targets hermetically via Bazel (-c opt)..."
  (cd "$REPO_ROOT" && bazel build -c opt \
    //java/rewind-agent:rewind-agent-all.jar \
    //java/rewind-gradle-plugin:rewind-gradle-plugin \
    //java/rewind-diagnose-plugin:rewind-diagnose-plugin \
    //native/rewind-trace:rewind_trace \
    //python:wheel \
    //python:rewindpy_native \
    //crates/...)

  echo "==> Build artifacts ready (Bazel):"
  echo "  - $REPO_ROOT/bazel-bin/crates/rewind-cli/rewind"
  echo "  - $REPO_ROOT/bazel-bin/crates/rewindjvm-cli/rewindjvm"
  echo "  - $REPO_ROOT/bazel-bin/crates/rewindpy-cli/rewindpy"
  echo "  - $REPO_ROOT/bazel-bin/java/rewind-agent/build/libs/rewind-agent-all.jar"
  echo "  - $REPO_ROOT/bazel-bin/java/rewind-gradle-plugin/build/libs/rewind-gradle-plugin-0.1.0.jar"
  echo "  - $REPO_ROOT/bazel-bin/java/rewind-diagnose-plugin/build/libs/rewind-diagnose-plugin-0.1.0.jar"
  exit 0
fi

JAR_RESOLVE_DIR=""
JAR_RESOLVE_INIT=""
JAR_OUTPUTS_FILE=""
CARGO_JSON_TMP=""
EMBED_VERIFY_DIR=""
cleanup_build_all() {
  if [[ -n "$EMBED_VERIFY_DIR" && ! -L "$EMBED_VERIFY_DIR" && -d "$EMBED_VERIFY_DIR" ]]; then
    rm -rf "$EMBED_VERIFY_DIR"
  fi
  if [[ -n "$CARGO_JSON_TMP" && -f "$CARGO_JSON_TMP" ]]; then
    rm -f "$CARGO_JSON_TMP"
  fi
  if [[ -n "$JAR_RESOLVE_INIT" && -f "$JAR_RESOLVE_INIT" ]]; then
    rm -f "$JAR_RESOLVE_INIT"
  fi
  if [[ -n "$JAR_RESOLVE_DIR" && ! -L "$JAR_RESOLVE_DIR" && -d "$JAR_RESOLVE_DIR" ]]; then
    rm -rf "$JAR_RESOLVE_DIR"
  fi
  if [[ -n "$JAR_OUTPUTS_FILE" && -f "$JAR_OUTPUTS_FILE" ]]; then
    rm -f "$JAR_OUTPUTS_FILE"
  fi
}
on_signal_exit() {
  local exit_code="$1"
  trap - INT TERM HUP
  exit "$exit_code"
}
trap cleanup_build_all EXIT
trap 'on_signal_exit 130' INT
trap 'on_signal_exit 143' TERM
trap 'on_signal_exit 129' HUP

canonical_path() {
  local target="$1"
  if [[ -d "$target" ]]; then
    (cd "$target" 2>/dev/null && pwd -P)
    return $?
  fi
  if command -v realpath >/dev/null 2>&1; then
    realpath "$target" 2>/dev/null && return 0
  fi
  local suffix=""
  local cur="$target"
  while [[ ! -d "$cur" ]]; do
    local parent
    parent="$(dirname "$cur")"
    if [[ "$parent" == "$cur" ]]; then
      break
    fi
    suffix="/$(basename "$cur")$suffix"
    cur="$parent"
  done
  if [[ -d "$cur" ]]; then
    local base
    base="$(cd "$cur" 2>/dev/null && pwd -P)" || return 1
    local resolved="$base"
    local part
    local IFS='/'
    for part in $suffix; do
      if [[ -z "$part" || "$part" == "." ]]; then
        continue
      elif [[ "$part" == ".." ]]; then
        if [[ "$resolved" != "/" ]]; then
          resolved="${resolved%/*}"
          [[ -z "$resolved" ]] && resolved="/"
        fi
      elif [[ "$resolved" == "/" ]]; then
        resolved="/$part"
      else
        resolved="$resolved/$part"
      fi
    done
    printf '%s\n' "$resolved"
    return 0
  fi
  printf '%s\n' "$target"
}

resolve_cargo_bin_executable() {
  local json_file="$1"
  local bin_name="$2"
  local py_cmd=""
  if command -v python3 >/dev/null 2>&1; then
    py_cmd="python3"
  elif command -v python >/dev/null 2>&1; then
    py_cmd="python"
  fi

  if [[ -n "$py_cmd" ]]; then
    local rc=0
    "$py_cmd" - "$json_file" "$bin_name" <<'PYEOF' || rc=$?
import json
import sys

json_path, bin_name = sys.argv[1], sys.argv[2]
saw_artifact = False
found_exe = None
open_kwargs = {"encoding": "utf-8", "errors": "surrogateescape"} if sys.version_info[0] >= 3 else {}
with open(json_path, "r", **open_kwargs) as fh:
    for line in fh:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except Exception:
            continue
        if not isinstance(msg, dict):
            continue
        if msg.get("reason") == "compiler-artifact":
            saw_artifact = True
            target = msg.get("target") or {}
            profile = msg.get("profile") or {}
            kinds = target.get("kind") or []
            exe = msg.get("executable")
            if (
                "bin" in kinds
                and target.get("name") == bin_name
                and not profile.get("test", False)
                and not isinstance(exe, bool)
                and isinstance(exe, str if sys.version_info[0] >= 3 else basestring)
                and exe
            ):
                found_exe = exe

if found_exe:
    sys.stdout.write(found_exe + "\n")
    sys.exit(0)
if saw_artifact:
    sys.exit(2)
sys.exit(3)
PYEOF
    if [[ "$rc" -eq 0 ]]; then
      return 0
    elif [[ "$rc" -eq 2 ]]; then
      return 1
    fi
  elif command -v jq >/dev/null 2>&1; then
    local exe=""
    exe="$(jq -r --arg name "$bin_name" '
      select(
        .reason == "compiler-artifact"
        and ((.target.kind // []) | index("bin")) != null
        and .target.name == $name
        and ((.profile.test // false) | not)
        and (.executable != null)
        and (.executable != "")
      ) | .executable
    ' "$json_file" 2>/dev/null | tail -n 1)" || true
    if [[ -n "$exe" ]]; then
      printf '%s\n' "$exe"
      return 0
    fi
    if jq -e 'select(.reason == "compiler-artifact")' "$json_file" >/dev/null 2>&1; then
      return 1
    fi
  fi

  if [[ -n "${CARGO_BUILD_TARGET:-}" ]]; then
    printf '%s\n' "$TARGET_DIR/$CARGO_BUILD_TARGET/$PROFILE_DIR/$bin_name"
  else
    printf '%s\n' "$TARGET_DIR/$PROFILE_DIR/$bin_name"
  fi
}

JAR_RESOLVE_DIR="$(mktemp -d "$ABS_TMP_PREFIX/rewind-jar-resolve.XXXXXX")"
JAR_RESOLVE_INIT="$JAR_RESOLVE_DIR/resolve.gradle"
JAR_OUTPUTS_FILE="$(mktemp "$ABS_TMP_PREFIX/rewind-jar-outputs.XXXXXX")"
cat > "$JAR_RESOLVE_INIT" <<'EOF'
gradle.projectsEvaluated {
  def outPath = System.getProperty("rewind.jarOutputsFile")
  if (outPath) {
    def specs = [
      ["AGENT_JAR", ":rewind-agent", "shadowJar"],
      ["GRADLE_PLUGIN_JAR", ":rewind-gradle-plugin", "jar"],
      ["DIAGNOSE_PLUGIN_JAR", ":rewind-diagnose-plugin", "jar"],
    ]
    def lines = []
    specs.each { spec ->
      def proj = rootProject.findProject(spec[1])
      def task = proj?.tasks?.findByName(spec[2])
      if (task != null && task.hasProperty("archiveFile")) {
        lines << "${spec[0]}=${task.archiveFile.get().asFile.absolutePath}"
      }
    }
    new File(outPath).text = lines.join("\n") + "\n"
  }
}
EOF

echo "==> Building Java agent, tracer JAR, and Gradle plugins (build + shadowJar)..."
(cd "$REPO_ROOT/java" && ./gradlew --no-daemon --no-configuration-cache \
  --init-script "$JAR_RESOLVE_INIT" \
  "-Drewind.jarOutputsFile=$JAR_OUTPUTS_FILE" \
  build shadowJar)

AGENT_JAR=""
GRADLE_PLUGIN_JAR=""
DIAGNOSE_PLUGIN_JAR=""
while IFS='=' read -r key val; do
  case "$key" in
    AGENT_JAR) AGENT_JAR="$val" ;;
    GRADLE_PLUGIN_JAR) GRADLE_PLUGIN_JAR="$val" ;;
    DIAGNOSE_PLUGIN_JAR) DIAGNOSE_PLUGIN_JAR="$val" ;;
  esac
done < "$JAR_OUTPUTS_FILE"

if [[ -z "$AGENT_JAR" || ! -f "$AGENT_JAR" || ! -s "$AGENT_JAR" ]]; then
  echo "Error: missing or empty agent JAR from :rewind-agent:shadowJar (${AGENT_JAR:-unset})" >&2
  exit 1
fi
if [[ -z "$GRADLE_PLUGIN_JAR" || ! -f "$GRADLE_PLUGIN_JAR" || ! -s "$GRADLE_PLUGIN_JAR" ]]; then
  echo "Error: missing or empty Gradle plugin JAR from :rewind-gradle-plugin:jar (${GRADLE_PLUGIN_JAR:-unset})" >&2
  exit 1
fi
if [[ -z "$DIAGNOSE_PLUGIN_JAR" || ! -f "$DIAGNOSE_PLUGIN_JAR" || ! -s "$DIAGNOSE_PLUGIN_JAR" ]]; then
  echo "Error: missing or empty diagnose plugin JAR from :rewind-diagnose-plugin:jar (${DIAGNOSE_PLUGIN_JAR:-unset})" >&2
  exit 1
fi

unset REWIND_SKIP_JVM_EMBED
export REWIND_EMBED_AGENT_JAR="$AGENT_JAR"
export REWIND_EMBED_GRADLE_PLUGIN_JAR="$GRADLE_PLUGIN_JAR"
export REWIND_EMBED_DIAGNOSE_PLUGIN_JAR="$DIAGNOSE_PLUGIN_JAR"

echo "==> Building Rust workspace (release) with embedded JVM JARs..."
PROFILE_DIR="release"
if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  case "$CARGO_TARGET_DIR" in
    /*) TARGET_DIR="$CARGO_TARGET_DIR" ;;
    *) TARGET_DIR="$CALLER_PWD/$CARGO_TARGET_DIR" ;;
  esac
else
  TARGET_DIR="$REPO_ROOT/target"
fi
TARGET_DIR="$(canonical_path "$TARGET_DIR")"
export CARGO_TARGET_DIR="$TARGET_DIR"

CARGO_JSON_TMP="$(mktemp "$ABS_TMP_PREFIX/rewind-cargo-build.XXXXXX")"
(cd "$REPO_ROOT" && cargo build --release --workspace --message-format=json-render-diagnostics > "$CARGO_JSON_TMP")

BUILT_REWIND=""
BUILT_REWINDJVM=""
BUILT_REWINDPY=""
for bin_name in rewind rewindjvm rewindpy; do
  BUILT_BIN=""
  if ! BUILT_BIN="$(resolve_cargo_bin_executable "$CARGO_JSON_TMP" "$bin_name")" || [[ -z "$BUILT_BIN" || ! -x "$BUILT_BIN" || ! -s "$BUILT_BIN" ]]; then
    echo "Error: cargo did not produce executable for $bin_name${BUILT_BIN:+ ($BUILT_BIN)}" >&2
    exit 1
  fi
  case "$bin_name" in
    rewind) BUILT_REWIND="$BUILT_BIN" ;;
    rewindjvm) BUILT_REWINDJVM="$BUILT_BIN" ;;
    rewindpy) BUILT_REWINDPY="$BUILT_BIN" ;;
  esac
done

echo "==> Verifying embedded JVM/Gradle artifacts in built rewind binary..."
EMBED_VERIFY_DIR="$(mktemp -d "$ABS_TMP_PREFIX/rewind-embed-verify.XXXXXX")"
mkdir -p "$EMBED_VERIFY_DIR/bin" "$EMBED_VERIFY_DIR/home" "$EMBED_VERIFY_DIR/extract"
cp "$BUILT_REWIND" "$EMBED_VERIFY_DIR/bin/rewind"
chmod +x "$EMBED_VERIFY_DIR/bin/rewind"

(
  cd "$EMBED_VERIFY_DIR" && \
  unset REWIND_AGENT_JAR REWIND_PLUGIN_JAR REWIND_DIAGNOSE_PLUGIN_JAR REWIND_GRADLE_INIT_SCRIPT REWIND_INIT_SCRIPT && \
  REWIND_HOME="$EMBED_VERIFY_DIR/home" "$EMBED_VERIFY_DIR/bin/rewind" setup gradle --dir "$EMBED_VERIFY_DIR/extract" >/dev/null
)
for pair in "rewind-agent-all.jar:$AGENT_JAR" \
            "rewind-gradle-plugin.jar:$GRADLE_PLUGIN_JAR" \
            "rewind-diagnose-plugin.jar:$DIAGNOSE_PLUGIN_JAR"; do
  name="${pair%%:*}"
  built="${pair#*:}"
  if [[ ! -s "$EMBED_VERIFY_DIR/extract/lib/$name" ]] || ! cmp -s "$EMBED_VERIFY_DIR/extract/lib/$name" "$built"; then
    echo "Error: freshly built rewind binary embedded a missing or stale $name (expected match with $built)" >&2
    exit 1
  fi
done
for script in rewind-init.gradle.kts rewind-diagnose-init.gradle.kts rewind-profile-init.gradle.kts; do
  if [[ ! -s "$EMBED_VERIFY_DIR/extract/gradle/$script" ]]; then
    echo "Error: freshly built rewind binary failed to extract $script" >&2
    exit 1
  fi
done
EMBED_STATUS_JSON="$(
  cd "$EMBED_VERIFY_DIR" && \
  unset REWIND_AGENT_JAR REWIND_PLUGIN_JAR REWIND_DIAGNOSE_PLUGIN_JAR REWIND_GRADLE_INIT_SCRIPT REWIND_INIT_SCRIPT && \
  REWIND_HOME="$EMBED_VERIFY_DIR/home" "$EMBED_VERIFY_DIR/bin/rewind" setup gradle --status --dir "$EMBED_VERIFY_DIR/extract" --json
)"
if command -v python3 >/dev/null 2>&1; then
  if ! printf '%s' "$EMBED_STATUS_JSON" | python3 -c '
import json, sys
data = json.load(sys.stdin)
arts = data.get("artifacts") or []
sys.exit(0 if data.get("artifactsCurrent") is True and len(arts) == 6 and all(a.get("state") == "current" for a in arts) else 1)
'; then
    echo "Error: freshly built rewind binary failed embedded artifact status validation" >&2
    exit 1
  fi
elif ! printf '%s' "$EMBED_STATUS_JSON" | grep -q '"artifactsCurrent":true' || \
     printf '%s' "$EMBED_STATUS_JSON" | grep -Eq '"state":"(unverified|stale|missing)"'; then
  echo "Error: freshly built rewind binary failed embedded artifact status validation" >&2
  exit 1
fi
rm -rf "$EMBED_VERIFY_DIR"
EMBED_VERIFY_DIR=""

echo "==> Build artifacts ready:"
echo "  - $BUILT_REWIND"
echo "  - $BUILT_REWINDJVM"
echo "  - $BUILT_REWINDPY"
echo "  - $AGENT_JAR"
echo "  - $GRADLE_PLUGIN_JAR"
echo "  - $DIAGNOSE_PLUGIN_JAR"
