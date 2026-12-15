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
  echo "  - $REPO_ROOT/bazel-bin/java/rewind-agent/build/libs/rewind-agent-all.jar"
  echo "  - $REPO_ROOT/bazel-bin/java/rewind-gradle-plugin/build/libs/rewind-gradle-plugin-0.1.0.jar"
  echo "  - $REPO_ROOT/bazel-bin/java/rewind-diagnose-plugin/build/libs/rewind-diagnose-plugin-0.1.0.jar"
  exit 0
fi

JAR_RESOLVE_INIT=""
JAR_OUTPUTS_FILE=""
cleanup_build_all() {
  if [[ -n "$JAR_RESOLVE_INIT" && -f "$JAR_RESOLVE_INIT" ]]; then
    rm -f "$JAR_RESOLVE_INIT"
  fi
  if [[ -n "$JAR_OUTPUTS_FILE" && -f "$JAR_OUTPUTS_FILE" ]]; then
    rm -f "$JAR_OUTPUTS_FILE"
  fi
}
trap cleanup_build_all EXIT

JAR_RESOLVE_INIT="$(mktemp "${TMPDIR:-/tmp}/rewind-jar-resolve.XXXXXX.gradle")"
JAR_OUTPUTS_FILE="$(mktemp "${TMPDIR:-/tmp}/rewind-jar-outputs.XXXXXX")"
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

export REWIND_EMBED_AGENT_JAR="$AGENT_JAR"
export REWIND_EMBED_GRADLE_PLUGIN_JAR="$GRADLE_PLUGIN_JAR"
export REWIND_EMBED_DIAGNOSE_PLUGIN_JAR="$DIAGNOSE_PLUGIN_JAR"

echo "==> Building Rust workspace (release) with embedded JVM JARs..."
(cd "$REPO_ROOT" && cargo build --release --workspace)

for bin_name in rewind rewindjvm rewindpy; do
  if [[ ! -x "$REPO_ROOT/target/release/$bin_name" ]]; then
    echo "Error: missing built binary at $REPO_ROOT/target/release/$bin_name" >&2
    exit 1
  fi
done

echo "==> Build artifacts ready:"
echo "  - $REPO_ROOT/target/release/rewind"
echo "  - $REPO_ROOT/target/release/rewindjvm"
echo "  - $REPO_ROOT/target/release/rewindpy"
echo "  - $AGENT_JAR"
echo "  - $GRADLE_PLUGIN_JAR"
echo "  - $DIAGNOSE_PLUGIN_JAR"
