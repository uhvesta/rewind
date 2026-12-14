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
PY_STAGE=""
PY_BACKUP=""
ENV_TMP=""
BIN_TMP=""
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
  if [[ -n "$BIN_TMP" && -f "$BIN_TMP" ]]; then
    rm -f "$BIN_TMP"
  fi
  if [[ -n "$ENV_TMP" && -f "$ENV_TMP" ]]; then
    rm -f "$ENV_TMP"
  fi
  if [[ -n "$PY_STAGE" && ! -L "$PY_STAGE" && -d "$PY_STAGE" ]]; then
    rm -rf "$PY_STAGE"
  fi
  if [[ -n "$PY_BACKUP" && ! -L "$PY_BACKUP" && -d "$PY_BACKUP" ]]; then
    if [[ -n "${REWIND_HOME:-}" && ! -e "$REWIND_HOME/python" && -d "$PY_BACKUP/python" ]]; then
      mv "$PY_BACKUP/python" "$REWIND_HOME/python" 2>/dev/null || true
    fi
    if [[ ! -e "$PY_BACKUP/python" ]]; then
      rm -rf "$PY_BACKUP"
    fi
  fi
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

verify_install_subpath() {
  local expected_root="$1"
  local rel_path="$2"
  local expect_dir="${3:-false}"
  if [[ -L "$expected_root" || ! -d "$expected_root" ]]; then
    echo "Error: expected installation root must be a non-symlink directory: $expected_root" >&2
    exit 1
  fi
  local canon_root
  canon_root="$(canonical_path "$expected_root")" || {
    echo "Error: cannot canonicalize installation root: $expected_root" >&2
    exit 1
  }
  if [[ "$canon_root" != "$expected_root" ]]; then
    echo "Error: installation root $expected_root is not canonical ($canon_root)" >&2
    exit 1
  fi

  local cur="$expected_root"
  local expected_parent="$expected_root"
  local part
  local IFS='/'
  for part in $rel_path; do
    [[ -z "$part" ]] && continue
    expected_parent="$cur"
    cur="$cur/$part"
    if [[ -L "$cur" ]]; then
      echo "Error: refusing symlinked installation path: $cur" >&2
      exit 1
    fi
    if [[ -e "$cur" ]]; then
      local canon_parent
      canon_parent="$(canonical_path "$expected_parent")" || {
        echo "Error: cannot canonicalize parent directory: $expected_parent" >&2
        exit 1
      }
      if [[ "$canon_parent" != "$expected_parent" ]]; then
        echo "Error: canonical parent of $cur ($canon_parent) does not match expected root ($expected_parent)" >&2
        exit 1
      fi
      local canon_cur
      canon_cur="$(canonical_path "$cur")" || {
        echo "Error: cannot canonicalize installation path: $cur" >&2
        exit 1
      }
      if [[ "$canon_cur" != "$cur" ]]; then
        echo "Error: installation path $cur resolves unexpectedly to $canon_cur" >&2
        exit 1
      fi
    fi
  done
  if [[ "$expect_dir" == "true" && -e "$cur" && ! -d "$cur" ]]; then
    echo "Error: expected directory at $cur, found non-directory" >&2
    exit 1
  fi
}

verify_rewind_home_layout() {
  verify_install_subpath "$REWIND_HOME" "lib" true
  verify_install_subpath "$REWIND_HOME" "lib/rewind-agent-all.jar" false
  verify_install_subpath "$REWIND_HOME" "lib/rewind-gradle-plugin.jar" false
  verify_install_subpath "$REWIND_HOME" "lib/rewind-diagnose-plugin.jar" false
  verify_install_subpath "$REWIND_HOME" "gradle" true
  verify_install_subpath "$REWIND_HOME" "gradle/rewind-init.gradle.kts" false
  verify_install_subpath "$REWIND_HOME" "gradle/rewind-diagnose-init.gradle.kts" false
  verify_install_subpath "$REWIND_HOME" "gradle/rewind-profile-init.gradle.kts" false
  verify_install_subpath "$REWIND_HOME" "python" true
  verify_install_subpath "$REWIND_HOME" "python/src" true
  verify_install_subpath "$REWIND_HOME" "python/src/rewindpy" true
  verify_install_subpath "$REWIND_HOME" "python/pyproject.toml" false
  verify_install_subpath "$REWIND_HOME" "env.sh" false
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
verify_rewind_home_layout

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
  BIN_TMP="$(mktemp "$BIN_DIR/.$bin.tmp.XXXXXX")"
  cp "$TARGET_DIR/$PROFILE_DIR/$bin" "$BIN_TMP"
  chmod +x "$BIN_TMP"
  mv -f "$BIN_TMP" "$BIN_DIR/$bin"
  BIN_TMP=""
  echo "Installed $BIN_DIR/$bin"
done

# 3. Gradle/JVM assets: let the installed `rewind` write exactly the asset set
#    `rewind setup gradle` manages (3 jars + 3 init scripts), then check the
#    jars it embedded are the ones just built (catches a stale/empty embed).
if [[ "$HAVE_JAVA" == "true" ]]; then
  verify_install_subpath "$REWIND_HOME" "lib" true
  verify_install_subpath "$REWIND_HOME" "gradle" true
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
verify_rewind_home_layout
PY_DEST="$REWIND_HOME/python"
PY_STAGE="$(mktemp -d "$REWIND_HOME/.python.staging.XXXXXX")"
chmod 0755 "$PY_STAGE"
mkdir -p "$PY_STAGE/src"
cp -R "$SRC_DIR/python/src/rewindpy" "$PY_STAGE/src/rewindpy"
cp "$SRC_DIR/python/pyproject.toml" "$PY_STAGE/pyproject.toml"
find "$PY_STAGE/src" -name __pycache__ -type d -prune -exec rm -rf {} +

verify_install_subpath "$REWIND_HOME" "python" true
verify_install_subpath "$REWIND_HOME" "python/src" true
verify_install_subpath "$REWIND_HOME" "python/src/rewindpy" true
verify_install_subpath "$REWIND_HOME" "python/pyproject.toml" false

if [[ -e "$PY_DEST" ]]; then
  PY_BACKUP="$(mktemp -d "$REWIND_HOME/.python.backup.XXXXXX")"
  mv "$PY_DEST" "$PY_BACKUP/python"
fi
if ! mv "$PY_STAGE" "$PY_DEST"; then
  if [[ -n "$PY_BACKUP" && -d "$PY_BACKUP/python" && ! -e "$PY_DEST" ]]; then
    mv "$PY_BACKUP/python" "$PY_DEST" || true
  fi
  echo "Error: failed to replace $PY_DEST from staging directory" >&2
  exit 1
fi
PY_STAGE=""
if [[ -n "$PY_BACKUP" ]]; then
  if [[ ! -L "$PY_BACKUP" && -d "$PY_BACKUP" && "$(canonical_path "$(dirname "$PY_BACKUP")")" == "$REWIND_HOME" ]]; then
    rm -rf "$PY_BACKUP"
  fi
  PY_BACKUP=""
fi
echo "Installed Python runtime to $REWIND_HOME/python/src/rewindpy"

verify_install_subpath "$REWIND_HOME" "env.sh" false
if [[ -d "$REWIND_HOME/env.sh" ]]; then
  echo "Error: $REWIND_HOME/env.sh is a directory" >&2
  exit 1
fi
ENV_TMP="$(mktemp "$REWIND_HOME/.env.sh.tmp.XXXXXX")"
{
  printf 'export REWIND_HOME=%q\n' "$REWIND_HOME"
  if [[ "$HAVE_JAVA" == "true" ]]; then
    printf 'export REWIND_AGENT_JAR=%q\n' "$REWIND_HOME/lib/rewind-agent-all.jar"
    printf 'export REWIND_PLUGIN_JAR=%q\n' "$REWIND_HOME/lib/rewind-gradle-plugin.jar"
    printf 'export REWIND_GRADLE_INIT_SCRIPT=%q\n' "$REWIND_HOME/gradle/rewind-init.gradle.kts"
    printf 'export REWIND_INIT_SCRIPT=%q\n' "$REWIND_HOME/gradle/rewind-init.gradle.kts"
  fi
  printf 'case ":$PATH:" in\n'
  printf '  *:%q:*) ;;\n' "$BIN_DIR"
  printf '  *) export PATH=%q":$PATH" ;;\n' "$BIN_DIR"
  printf 'esac\n'
} > "$ENV_TMP"
chmod 0644 "$ENV_TMP"
mv -f "$ENV_TMP" "$REWIND_HOME/env.sh"
ENV_TMP=""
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
