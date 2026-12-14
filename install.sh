#!/usr/bin/env bash
set -euo pipefail

REPO_URL="${REWIND_REPO_URL:-https://github.com/uhvesta/rewind.git}"
REWIND_HOME="${REWIND_HOME:-$HOME/.rewind}"
BIN_DIR="${REWIND_BIN_DIR:-$HOME/.local/bin}"
PROFILE="${REWIND_INSTALL_PROFILE:-release}"
GRADLE_MAX_WORKERS="${REWIND_GRADLE_MAX_WORKERS:-2}"
BINS="rewind rewindjvm rewindpy"
INSTALL_PLUGINS=false
TMP_DIR=""
WARNINGS=0

for arg in "$@"; do
  case "$arg" in
    --with-plugins) INSTALL_PLUGINS=true ;;
    -h|--help)
      cat <<'EOF'
Usage: install.sh [--with-plugins]

Builds and installs, from one source checkout:
  REWIND_BIN_DIR/  rewind, rewindjvm, rewindpy
  REWIND_HOME/lib/     rewind-agent-all.jar, rewind-gradle-plugin.jar,
                       rewind-diagnose-plugin.jar                 (needs java)
  REWIND_HOME/gradle/  rewind-init.gradle.kts, rewind-diagnose-init.gradle.kts,
                       rewind-profile-init.gradle.kts             (needs java)
  REWIND_HOME/python/  the rewindpy runtime (python/src/rewindpy)
  REWIND_HOME/env.sh   exports REWIND_HOME and PATH

The JVM agent and Gradle plugin jars are built first so that the binaries
embed them. Nothing is written outside REWIND_HOME and REWIND_BIN_DIR, apart
from cargo/Gradle build outputs and caches.

Environment:
  REWIND_HOME             install root (default: ~/.rewind)
  REWIND_BIN_DIR          binary directory (default: ~/.local/bin)
  REWIND_INSTALL_PROFILE  release (default) or dev (debug build, for testing)
  REWIND_SRC_DIR          build from this checkout instead of the script's own
                          directory or a fresh clone of REWIND_REPO_URL
  REWIND_REPO_URL         repository to clone when no checkout is found
  REWIND_GRADLE_MAX_WORKERS  Gradle --max-workers (default: 2)
  CARGO_TARGET_DIR        Cargo target directory (relative paths resolve from PWD)

Options:
  --with-plugins   Also install agent plugins for detected CLIs (claude, copilot, agy)

Exits non-zero if any build or install step fails.
EOF
      exit 0
      ;;
    *)
      echo "Error: unknown argument: $arg (see --help)" >&2
      exit 2
      ;;
  esac
done

case "$PROFILE" in
  release) CARGO_PROFILE_FLAG="--release"; PROFILE_DIR="release" ;;
  dev) CARGO_PROFILE_FLAG=""; PROFILE_DIR="debug" ;;
  *)
    echo "Error: REWIND_INSTALL_PROFILE must be 'release' or 'dev' (got '$PROFILE')" >&2
    exit 2
    ;;
esac

warn() {
  echo "Warning: $*" >&2
  WARNINGS=$((WARNINGS + 1))
}

cleanup() {
  if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup EXIT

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
    if [[ "$base" == "/" ]]; then
      printf '/%s\n' "${suffix#/}"
    else
      printf '%s%s\n' "$base" "$suffix"
    fi
    return 0
  fi
  printf '%s\n' "$target"
}

paths_overlap() {
  local a="$1"
  local b="$2"
  if [[ "$a" == "$b" ]]; then
    return 0
  fi
  if [[ "$a" == "/" ]]; then
    [[ "$b" == "/"* ]] && return 0
  elif [[ "$b" == "$a/"* ]]; then
    return 0
  fi
  if [[ "$b" == "/" ]]; then
    [[ "$a" == "/"* ]] && return 0
  elif [[ "$a" == "$b/"* ]]; then
    return 0
  fi
  return 1
}

check_install_paths_safe() {
  local canon_src canon_src_py_src dest canon_dest
  canon_src="$(canonical_path "$SRC_DIR")"
  canon_src_py_src="$(canonical_path "$canon_src/python/src")"

  for dest in \
    "$REWIND_HOME" \
    "$REWIND_HOME/lib" \
    "$REWIND_HOME/gradle" \
    "$REWIND_HOME/python" \
    "$REWIND_HOME/python/src" \
    "$REWIND_HOME/python/pyproject.toml" \
    "$REWIND_HOME/env.sh"; do
    canon_dest="$(canonical_path "$dest")"
    if paths_overlap "$canon_dest" "$canon_src"; then
      echo "Error: destination $dest ($canon_dest) must not equal, lie inside, or contain SRC_DIR ($canon_src)" >&2
      exit 1
    fi
    if paths_overlap "$canon_dest" "$canon_src_py_src"; then
      echo "Error: destination $dest ($canon_dest) overlaps source directory $canon_src_py_src" >&2
      exit 1
    fi
  done
}

CALLER_PWD="$(pwd -P)"

SCRIPT_DIR=""
if [[ -n "${BASH_SOURCE[0]:-}" && -f "${BASH_SOURCE[0]}" ]]; then
  SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
fi

if [[ -n "${REWIND_SRC_DIR:-}" ]]; then
  if [[ ! -f "$REWIND_SRC_DIR/Cargo.toml" || ! -d "$REWIND_SRC_DIR/crates/rewind-core" ]]; then
    echo "Error: REWIND_SRC_DIR=$REWIND_SRC_DIR is not a Rewind checkout" >&2
    exit 1
  fi
  SRC_DIR="$(cd "$REWIND_SRC_DIR" && pwd -P)"
elif [[ -n "$SCRIPT_DIR" && -f "$SCRIPT_DIR/Cargo.toml" && -d "$SCRIPT_DIR/crates/rewind-core" ]]; then
  SRC_DIR="$SCRIPT_DIR"
else
  TMP_DIR="$(mktemp -d)"
  echo "Cloning $REPO_URL..."
  git clone --depth 1 "$REPO_URL" "$TMP_DIR" >/dev/null
  SRC_DIR="$(cd "$TMP_DIR" && pwd -P)"
fi

check_install_paths_safe

if ! command -v cargo >/dev/null 2>&1; then
  echo "Error: cargo is required (install Rust via https://rustup.rs)" >&2
  exit 1
fi

mkdir -p "$BIN_DIR" "$REWIND_HOME"
REWIND_HOME="$(cd "$REWIND_HOME" && pwd -P)"
BIN_DIR="$(cd "$BIN_DIR" && pwd -P)"
check_install_paths_safe

# 1. JVM jars first: the Rust build scripts (crates/rewind-cli/build.rs,
#    crates/rewindjvm-cli/build.rs) embed whatever jars exist at cargo build time.
AGENT_JAR="$SRC_DIR/java/rewind-agent/build/libs/rewind-agent-all.jar"
GRADLE_PLUGIN_JAR="$SRC_DIR/java/rewind-gradle-plugin/build/libs/rewind-gradle-plugin-0.1.0.jar"
DIAGNOSE_PLUGIN_JAR="$SRC_DIR/java/rewind-diagnose-plugin/build/libs/rewind-diagnose-plugin-0.1.0.jar"
HAVE_JAVA=false
if command -v java >/dev/null 2>&1; then
  HAVE_JAVA=true
  echo "Building JVM agent jar, Gradle plugin and diagnose plugin..."
  (cd "$SRC_DIR/java" && ./gradlew --no-daemon --max-workers="$GRADLE_MAX_WORKERS" --console=plain -q \
    :rewind-agent:shadowJar :rewind-gradle-plugin:jar :rewind-diagnose-plugin:jar)
  for jar in "$AGENT_JAR" "$GRADLE_PLUGIN_JAR" "$DIAGNOSE_PLUGIN_JAR"; do
    if [[ ! -s "$jar" ]]; then
      echo "Error: Gradle build did not produce $jar" >&2
      exit 1
    fi
  done
else
  warn "java not found on PATH: the JVM agent, Gradle plugin and init scripts are NOT installed and the binaries embed no jars (Python-only install)."
fi

# 2. All three binaries from the same checkout, with the locked dependency graph.
echo "Building Rust CLIs ($BINS, profile=$PROFILE)..."
CARGO_BIN_ARGS=""
for bin in $BINS; do
  CARGO_BIN_ARGS="$CARGO_BIN_ARGS --bin $bin"
done
if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  case "$CARGO_TARGET_DIR" in
    /*) TARGET_DIR="$CARGO_TARGET_DIR" ;;
    *) TARGET_DIR="$CALLER_PWD/$CARGO_TARGET_DIR" ;;
  esac
else
  TARGET_DIR="$SRC_DIR/target"
fi
TARGET_DIR="$(canonical_path "$TARGET_DIR")"
export CARGO_TARGET_DIR="$TARGET_DIR"

# shellcheck disable=SC2086 # word splitting of the flag lists is intended
cargo build --locked ${CARGO_PROFILE_FLAG:+$CARGO_PROFILE_FLAG} --manifest-path "$SRC_DIR/Cargo.toml" $CARGO_BIN_ARGS

for bin in $BINS; do
  if [[ ! -x "$TARGET_DIR/$PROFILE_DIR/$bin" ]]; then
    echo "Error: cargo did not produce $TARGET_DIR/$PROFILE_DIR/$bin" >&2
    exit 1
  fi
  cp "$TARGET_DIR/$PROFILE_DIR/$bin" "$BIN_DIR/$bin.tmp.$$"
  chmod +x "$BIN_DIR/$bin.tmp.$$"
  mv -f "$BIN_DIR/$bin.tmp.$$" "$BIN_DIR/$bin"
  echo "Installed $BIN_DIR/$bin"
done

# 3. Gradle/JVM assets: let the installed `rewind` write exactly the asset set
#    `rewind setup gradle` manages (3 jars + 3 init scripts), then check the
#    jars it embedded are the ones just built (catches a stale/empty embed).
if [[ "$HAVE_JAVA" == "true" ]]; then
  echo "Installing JVM agent, Gradle plugins and init scripts into $REWIND_HOME..."
  (cd "$REWIND_HOME" && "$BIN_DIR/rewind" setup gradle --dir "$REWIND_HOME" >/dev/null)
  for pair in "rewind-agent-all.jar:$AGENT_JAR" \
              "rewind-gradle-plugin.jar:$GRADLE_PLUGIN_JAR" \
              "rewind-diagnose-plugin.jar:$DIAGNOSE_PLUGIN_JAR"; do
    name="${pair%%:*}"
    built="${pair#*:}"
    if ! cmp -s "$REWIND_HOME/lib/$name" "$built"; then
      echo "Error: $REWIND_HOME/lib/$name differs from the freshly built $built; the binaries embedded a stale or missing jar" >&2
      exit 1
    fi
    echo "Installed $REWIND_HOME/lib/$name"
  done
  for script in rewind-init.gradle.kts rewind-diagnose-init.gradle.kts rewind-profile-init.gradle.kts; do
    if [[ ! -s "$REWIND_HOME/gradle/$script" ]]; then
      echo "Error: $REWIND_HOME/gradle/$script was not installed" >&2
      exit 1
    fi
    echo "Installed $REWIND_HOME/gradle/$script"
  done
fi

# 4. Python runtime. rewindpy falls back to $REWIND_HOME/python/src when the
#    target interpreter cannot import rewindpy itself.
check_install_paths_safe
rm -rf "$REWIND_HOME/python/src"
mkdir -p "$REWIND_HOME/python/src"
cp -R "$SRC_DIR/python/src/rewindpy" "$REWIND_HOME/python/src/rewindpy"
cp "$SRC_DIR/python/pyproject.toml" "$REWIND_HOME/python/pyproject.toml"
find "$REWIND_HOME/python/src" -name __pycache__ -type d -prune -exec rm -rf {} +
echo "Installed Python runtime to $REWIND_HOME/python/src/rewindpy"

{
  echo "export REWIND_HOME=\"$REWIND_HOME\""
  if [[ "$HAVE_JAVA" == "true" ]]; then
    echo "export REWIND_AGENT_JAR=\"$REWIND_HOME/lib/rewind-agent-all.jar\""
    echo "export REWIND_PLUGIN_JAR=\"$REWIND_HOME/lib/rewind-gradle-plugin.jar\""
    echo "export REWIND_GRADLE_INIT_SCRIPT=\"$REWIND_HOME/gradle/rewind-init.gradle.kts\""
    echo "export REWIND_INIT_SCRIPT=\"$REWIND_HOME/gradle/rewind-init.gradle.kts\""
  fi
  echo "case \":\$PATH:\" in"
  echo "  *\":$BIN_DIR:\"*) ;;"
  echo "  *) export PATH=\"$BIN_DIR:\$PATH\" ;;"
  echo "esac"
} > "$REWIND_HOME/env.sh"
echo "Wrote $REWIND_HOME/env.sh"

# Agent plugins are optional; report each failure instead of hiding it.
try_plugin_step() {
  if ! "$@"; then
    warn "plugin step failed: $*"
  fi
}
if [[ "$INSTALL_PLUGINS" == "true" ]]; then
  if command -v claude >/dev/null 2>&1; then
    try_plugin_step claude plugin marketplace add uhvesta/rewind
    try_plugin_step claude plugin install rewind@rewind
  fi
  if command -v copilot >/dev/null 2>&1; then
    try_plugin_step copilot plugin marketplace add uhvesta/rewind
    try_plugin_step copilot plugin install rewind@rewind
  fi
  if command -v agy >/dev/null 2>&1; then
    try_plugin_step agy plugin link rewind "$REPO_URL"
    try_plugin_step agy plugin install rewind@rewind
  fi
fi

if [[ "$HAVE_JAVA" == "true" ]]; then
  JVM_SUMMARY="  JVM agent:     $REWIND_HOME/lib/rewind-agent-all.jar
  Gradle jars:   $REWIND_HOME/lib/rewind-gradle-plugin.jar, rewind-diagnose-plugin.jar
  Gradle init:   $REWIND_HOME/gradle/rewind-init.gradle.kts
                 $REWIND_HOME/gradle/rewind-diagnose-init.gradle.kts
                 $REWIND_HOME/gradle/rewind-profile-init.gradle.kts"
else
  JVM_SUMMARY="  JVM/Gradle:    NOT installed (java was not on PATH)"
fi

cat <<EOF

Rewind installed (profile=$PROFILE, source=$SRC_DIR)

  Binaries:      $BIN_DIR/{rewind,rewindjvm,rewindpy}
$JVM_SUMMARY
  Python:        $REWIND_HOME/python/src/rewindpy

Add to your shell profile (~/.zshrc or ~/.bashrc):
  source "$REWIND_HOME/env.sh"

Then:
  rewind --help
  ./gradlew -I "$REWIND_HOME/gradle/rewind-init.gradle.kts" rewindCheck -Prewind.test=com.example.MyTest#myTest
  ./gradlew -I "$REWIND_HOME/gradle/rewind-init.gradle.kts" build --rerun-tasks -Prewind.taskOrderSeed=42
EOF

if [[ "$WARNINGS" -gt 0 ]]; then
  echo "" >&2
  echo "Completed with $WARNINGS warning(s); see above." >&2
fi
