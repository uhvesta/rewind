#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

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
  echo "  - $REPO_ROOT/bazel-bin/crates/rewind-mcp/rewind-mcp"
  echo "  - $REPO_ROOT/bazel-bin/java/rewind-agent/build/libs/rewind-agent-all.jar"
  echo "  - $REPO_ROOT/bazel-bin/java/rewind-gradle-plugin/build/libs/rewind-gradle-plugin-0.1.0.jar"
  echo "  - $REPO_ROOT/bazel-bin/java/rewind-diagnose-plugin/build/libs/rewind-diagnose-plugin-0.1.0.jar"
  exit 0
fi

resolve_single_jar() {
  local dir="$1"
  local pattern="$2"
  local best=""
  local candidate
  shopt -s nullglob
  for candidate in "$dir"/$pattern; do
    case "$candidate" in
      *-sources.jar|*-javadoc.jar|*-plain.jar) continue ;;
    esac
    if [[ -z "$best" || "$candidate" -nt "$best" ]]; then
      best="$candidate"
    fi
  done
  shopt -u nullglob
  printf '%s' "$best"
}

echo "==> Building Java agent, tracer JAR, and Gradle plugins (build + shadowJar)..."
(cd "$REPO_ROOT/java" && ./gradlew --no-daemon build shadowJar)

AGENT_JAR="$REPO_ROOT/java/rewind-agent/build/libs/rewind-agent-all.jar"
GRADLE_PLUGIN_JAR="$(resolve_single_jar "$REPO_ROOT/java/rewind-gradle-plugin/build/libs" "rewind-gradle-plugin-*.jar")"
if [[ -z "$GRADLE_PLUGIN_JAR" && -f "$REPO_ROOT/java/rewind-gradle-plugin/build/libs/rewind-gradle-plugin.jar" ]]; then
  GRADLE_PLUGIN_JAR="$REPO_ROOT/java/rewind-gradle-plugin/build/libs/rewind-gradle-plugin.jar"
fi
DIAGNOSE_PLUGIN_JAR="$(resolve_single_jar "$REPO_ROOT/java/rewind-diagnose-plugin/build/libs" "rewind-diagnose-plugin-*.jar")"
if [[ -z "$DIAGNOSE_PLUGIN_JAR" && -f "$REPO_ROOT/java/rewind-diagnose-plugin/build/libs/rewind-diagnose-plugin.jar" ]]; then
  DIAGNOSE_PLUGIN_JAR="$REPO_ROOT/java/rewind-diagnose-plugin/build/libs/rewind-diagnose-plugin.jar"
fi

if [[ ! -s "$AGENT_JAR" ]]; then
  echo "Error: missing or empty agent JAR at $AGENT_JAR" >&2
  exit 1
fi
if [[ -z "$GRADLE_PLUGIN_JAR" || ! -s "$GRADLE_PLUGIN_JAR" ]]; then
  echo "Error: missing or empty Gradle plugin JAR under $REPO_ROOT/java/rewind-gradle-plugin/build/libs/" >&2
  exit 1
fi
if [[ -z "$DIAGNOSE_PLUGIN_JAR" || ! -s "$DIAGNOSE_PLUGIN_JAR" ]]; then
  echo "Error: missing or empty diagnose plugin JAR under $REPO_ROOT/java/rewind-diagnose-plugin/build/libs/" >&2
  exit 1
fi

export REWIND_EMBED_AGENT_JAR="$AGENT_JAR"
export REWIND_EMBED_GRADLE_PLUGIN_JAR="$GRADLE_PLUGIN_JAR"
export REWIND_EMBED_DIAGNOSE_PLUGIN_JAR="$DIAGNOSE_PLUGIN_JAR"

echo "==> Building Rust workspace (release) with embedded JVM JARs..."
(cd "$REPO_ROOT" && cargo build --release --workspace)

for bin_name in rewind rewindjvm rewindpy rewind-mcp; do
  if [[ ! -x "$REPO_ROOT/target/release/$bin_name" ]]; then
    echo "Error: missing built binary at $REPO_ROOT/target/release/$bin_name" >&2
    exit 1
  fi
done

echo "==> Build artifacts ready:"
echo "  - $REPO_ROOT/target/release/rewind"
echo "  - $REPO_ROOT/target/release/rewindjvm"
echo "  - $REPO_ROOT/target/release/rewindpy"
echo "  - $REPO_ROOT/target/release/rewind-mcp"
echo "  - $AGENT_JAR"
echo "  - $GRADLE_PLUGIN_JAR"
echo "  - $DIAGNOSE_PLUGIN_JAR"
