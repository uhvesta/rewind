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
PY_ROOT=""
PY_SRC=""
PY_PKG_DEST=""
PY_TOML_DEST=""
PY_MARKER=""
PY_OWNER_ID="rewind-installer-owner=python-runtime-v1"
PY_STAGE=""
PY_BACKUP=""
PY_TOML_TMP=""
PY_MARKER_TMP=""
PY_TXN_ACTIVE=false
PY_HAD_PKG=false
PY_HAD_TOML=false
PY_HAD_MARKER=false
ENV_TMP=""
BIN_TMP=""
STAGED_REWIND_TMP=""
STAGED_REWINDJVM_TMP=""
STAGED_REWINDPY_TMP=""
CARGO_JSON_TMP=""
JAR_RESOLVE_DIR=""
JAR_RESOLVE_INIT=""
JAR_OUTPUTS_FILE=""
EMBED_VERIFY_DIR=""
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
  CARGO_BUILD_TARGET      Cargo target triple (defaults to host target)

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

rollback_python_transaction() {
  if [[ "$PY_TXN_ACTIVE" != "true" ]]; then
    return 0
  fi
  local rollback_ok=true

  if [[ -n "$PY_BACKUP" && -e "$PY_BACKUP/rewindpy" ]]; then
    if [[ -d "$PY_BACKUP/rewindpy" && ! -L "$PY_BACKUP/rewindpy" ]]; then
      if [[ -e "$PY_PKG_DEST" && ! -L "$PY_PKG_DEST" && -d "$PY_PKG_DEST" && -n "$PY_SRC" && "$(canonical_path "$(dirname "$PY_PKG_DEST")" 2>/dev/null || true)" == "$PY_SRC" ]]; then
        rm -rf "$PY_PKG_DEST" 2>/dev/null || rollback_ok=false
      fi
      if [[ ! -e "$PY_PKG_DEST" ]]; then
        mv "$PY_BACKUP/rewindpy" "$PY_PKG_DEST" 2>/dev/null || rollback_ok=false
      else
        rollback_ok=false
      fi
    else
      rollback_ok=false
    fi
  elif [[ "$PY_HAD_PKG" == "true" ]]; then
    if [[ ! -d "$PY_PKG_DEST" || -L "$PY_PKG_DEST" ]]; then
      rollback_ok=false
    fi
  else
    if [[ -e "$PY_PKG_DEST" && ! -L "$PY_PKG_DEST" && -d "$PY_PKG_DEST" && -n "$PY_SRC" && "$(canonical_path "$(dirname "$PY_PKG_DEST")" 2>/dev/null || true)" == "$PY_SRC" ]]; then
      rm -rf "$PY_PKG_DEST" 2>/dev/null || rollback_ok=false
    fi
  fi

  if [[ -n "$PY_BACKUP" && -e "$PY_BACKUP/pyproject.toml" ]]; then
    if [[ -f "$PY_BACKUP/pyproject.toml" && ! -L "$PY_BACKUP/pyproject.toml" ]]; then
      if [[ -f "$PY_TOML_DEST" && ! -L "$PY_TOML_DEST" ]] && cmp -s "$PY_BACKUP/pyproject.toml" "$PY_TOML_DEST" 2>/dev/null; then
        :
      else
        mv -f "$PY_BACKUP/pyproject.toml" "$PY_TOML_DEST" 2>/dev/null || rollback_ok=false
      fi
    else
      rollback_ok=false
    fi
  elif [[ "$PY_HAD_TOML" == "true" ]]; then
    if [[ ! -f "$PY_TOML_DEST" || -L "$PY_TOML_DEST" ]]; then
      rollback_ok=false
    fi
  elif [[ -n "$PY_TOML_DEST" ]]; then
    rm -f "$PY_TOML_DEST" 2>/dev/null || rollback_ok=false
  fi

  if [[ -n "$PY_BACKUP" && -e "$PY_BACKUP/.rewind-installed" ]]; then
    if [[ -f "$PY_BACKUP/.rewind-installed" && ! -L "$PY_BACKUP/.rewind-installed" ]]; then
      if [[ -f "$PY_MARKER" && ! -L "$PY_MARKER" ]] && cmp -s "$PY_BACKUP/.rewind-installed" "$PY_MARKER" 2>/dev/null; then
        :
      else
        mv -f "$PY_BACKUP/.rewind-installed" "$PY_MARKER" 2>/dev/null || rollback_ok=false
      fi
    else
      rollback_ok=false
    fi
  elif [[ "$PY_HAD_MARKER" == "true" ]]; then
    if [[ ! -f "$PY_MARKER" || -L "$PY_MARKER" ]]; then
      rollback_ok=false
    fi
  elif [[ -n "$PY_MARKER" ]]; then
    rm -f "$PY_MARKER" 2>/dev/null || rollback_ok=false
  fi

  if [[ "$rollback_ok" == "true" ]]; then
    PY_TXN_ACTIVE=false
  fi
}

cleanup() {
  if [[ "$PY_TXN_ACTIVE" == "true" ]]; then
    rollback_python_transaction
  fi
  if [[ -n "$BIN_TMP" && -f "$BIN_TMP" ]]; then
    rm -f "$BIN_TMP"
  fi
  local staged_tmp
  for staged_tmp in "$STAGED_REWIND_TMP" "$STAGED_REWINDJVM_TMP" "$STAGED_REWINDPY_TMP"; do
    [[ -n "$staged_tmp" && -f "$staged_tmp" ]] && rm -f "$staged_tmp"
  done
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
  if [[ -n "$EMBED_VERIFY_DIR" && ! -L "$EMBED_VERIFY_DIR" && -d "$EMBED_VERIFY_DIR" ]]; then
    rm -rf "$EMBED_VERIFY_DIR"
  fi
  if [[ -n "$ENV_TMP" && -f "$ENV_TMP" ]]; then
    rm -f "$ENV_TMP"
  fi
  if [[ -n "$PY_TOML_TMP" && -f "$PY_TOML_TMP" ]]; then
    rm -f "$PY_TOML_TMP"
  fi
  if [[ -n "$PY_MARKER_TMP" && -f "$PY_MARKER_TMP" ]]; then
    rm -f "$PY_MARKER_TMP"
  fi
  if [[ -n "$PY_STAGE" && ! -L "$PY_STAGE" && -d "$PY_STAGE" ]]; then
    rm -rf "$PY_STAGE"
  fi
  if [[ -n "$PY_BACKUP" && ! -L "$PY_BACKUP" && -d "$PY_BACKUP" && "$PY_TXN_ACTIVE" != "true" ]]; then
    rm -rf "$PY_BACKUP"
  fi
  if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
    rm -rf "$TMP_DIR"
  fi
}

on_signal_exit() {
  local exit_code="$1"
  trap - INT TERM HUP
  exit "$exit_code"
}
trap cleanup EXIT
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
  verify_install_subpath "$REWIND_HOME" "python/.rewind-installed" false
  verify_install_subpath "$REWIND_HOME" "env.sh" false
}

check_install_paths_safe() {
  local canon_src canon_src_py_src canon_home canon_bin dest canon_dest
  canon_src="$(canonical_path "$SRC_DIR")"
  canon_src_py_src="$(canonical_path "$canon_src/python/src")"
  canon_home="$(canonical_path "$REWIND_HOME")"
  canon_bin="$(canonical_path "$BIN_DIR")"

  local canon_py_dest canon_lib_dest canon_gradle_dest canon_env_dest
  canon_py_dest="$(canonical_path "$REWIND_HOME/python")"
  canon_lib_dest="$(canonical_path "$REWIND_HOME/lib")"
  canon_gradle_dest="$(canonical_path "$REWIND_HOME/gradle")"
  canon_env_dest="$(canonical_path "$REWIND_HOME/env.sh")"

  if [[ "$canon_bin" == "$canon_py_dest" || "$canon_bin" == "$canon_py_dest/"* || "$canon_py_dest" == "/" ]]; then
    echo "Error: REWIND_BIN_DIR ($BIN_DIR -> $canon_bin) must not overlap or lie inside $REWIND_HOME/python ($canon_py_dest)" >&2
    exit 1
  fi
  local protected
  for protected in "$canon_lib_dest" "$canon_gradle_dest" "$canon_env_dest"; do
    if [[ "$canon_bin" == "$protected" || "$canon_bin" == "$protected/"* ]]; then
      echo "Error: REWIND_BIN_DIR ($BIN_DIR -> $canon_bin) overlaps protected directory $protected" >&2
      exit 1
    fi
  done
  local bin canon_bin_target
  for bin in $BINS; do
    canon_bin_target="$(canonical_path "$BIN_DIR/$bin")"
    if paths_overlap "$canon_bin_target" "$canon_py_dest" || \
       paths_overlap "$canon_bin_target" "$canon_lib_dest" || \
       paths_overlap "$canon_bin_target" "$canon_gradle_dest" || \
       paths_overlap "$canon_bin_target" "$canon_env_dest" || \
       [[ "$canon_bin_target" == "$canon_home" || "$canon_home" == "$canon_bin_target/"* ]]; then
      echo "Error: binary destination $BIN_DIR/$bin ($canon_bin_target) overlaps REWIND_HOME layout under $canon_home" >&2
      exit 1
    fi
  done

  for dest in \
    "$REWIND_HOME" \
    "$REWIND_HOME/lib" \
    "$REWIND_HOME/gradle" \
    "$REWIND_HOME/python" \
    "$REWIND_HOME/python/src" \
    "$REWIND_HOME/python/src/rewindpy" \
    "$REWIND_HOME/python/pyproject.toml" \
    "$REWIND_HOME/python/.rewind-installed" \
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

verify_bin_destinations() {
  local bin
  for bin in $BINS; do
    if [[ -d "$BIN_DIR/$bin" ]]; then
      if [[ -L "$BIN_DIR/$bin" ]]; then
        echo "Error: refusing to install binary over directory symlink at $BIN_DIR/$bin" >&2
      else
        echo "Error: refusing to install binary over existing directory at $BIN_DIR/$bin" >&2
      fi
      exit 1
    fi
  done
}

has_py_ownership_marker() {
  [[ -f "$PY_MARKER" && ! -L "$PY_MARKER" ]] && grep -qx "$PY_OWNER_ID" "$PY_MARKER" 2>/dev/null
}

verify_python_destination_and_ownership() {
  PY_ROOT="$REWIND_HOME/python"
  PY_SRC="$PY_ROOT/src"
  PY_PKG_DEST="$PY_SRC/rewindpy"
  PY_TOML_DEST="$PY_ROOT/pyproject.toml"
  PY_MARKER="$PY_ROOT/.rewind-installed"
  PY_OWNER_ID="rewind-installer-owner=python-runtime-v1"

  if [[ -e "$PY_TOML_DEST" && -d "$PY_TOML_DEST" ]]; then
    echo "Error: expected file at $PY_TOML_DEST, found directory" >&2
    exit 1
  fi
  if [[ -e "$PY_MARKER" && -d "$PY_MARKER" ]]; then
    echo "Error: expected file at $PY_MARKER, found directory" >&2
    exit 1
  fi
  if [[ -e "$PY_PKG_DEST" && ! -d "$PY_PKG_DEST" ]]; then
    echo "Error: expected directory at $PY_PKG_DEST, found non-directory" >&2
    exit 1
  fi

  if [[ -e "$PY_MARKER" || -L "$PY_MARKER" ]]; then
    if ! has_py_ownership_marker; then
      echo "Error: invalid ownership marker at $PY_MARKER; refusing to modify $PY_ROOT" >&2
      exit 1
    fi
  fi
  if [[ -e "$PY_PKG_DEST" || -L "$PY_PKG_DEST" || -e "$PY_TOML_DEST" || -L "$PY_TOML_DEST" ]]; then
    if ! has_py_ownership_marker; then
      echo "Error: refusing to overwrite existing Python files in $PY_ROOT without ownership marker ($PY_MARKER)" >&2
      exit 1
    fi
  fi
}

CALLER_PWD="$(pwd -P)"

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
  TMP_DIR="$(mktemp -d "$ABS_TMP_PREFIX/rewind-src.XXXXXX")"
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
verify_bin_destinations
verify_python_destination_and_ownership

# 1. JVM jars first: the Rust build scripts (crates/rewind-cli/build.rs,
#    crates/rewindjvm-cli/build.rs) embed whatever jars are exported via
#    REWIND_EMBED_*_JAR (or exist in workspace) at cargo build time unless
#    REWIND_SKIP_JVM_EMBED=1 is set (used for Python-only installs).
AGENT_JAR=""
GRADLE_PLUGIN_JAR=""
DIAGNOSE_PLUGIN_JAR=""
HAVE_JAVA=false
if command -v java >/dev/null 2>&1 && command -v javac >/dev/null 2>&1 \
   && java -version >/dev/null 2>&1 && javac -version >/dev/null 2>&1; then
  HAVE_JAVA=true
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
  echo "Building JVM agent jar, Gradle plugin and diagnose plugin..."
  (cd "$SRC_DIR/java" && ./gradlew --no-daemon --no-configuration-cache \
    --max-workers="$GRADLE_MAX_WORKERS" --console=plain -q \
    --init-script "$JAR_RESOLVE_INIT" \
    "-Drewind.jarOutputsFile=$JAR_OUTPUTS_FILE" \
    :rewind-agent:shadowJar :rewind-gradle-plugin:jar :rewind-diagnose-plugin:jar)
  while IFS='=' read -r key val; do
    case "$key" in
      AGENT_JAR) AGENT_JAR="$val" ;;
      GRADLE_PLUGIN_JAR) GRADLE_PLUGIN_JAR="$val" ;;
      DIAGNOSE_PLUGIN_JAR) DIAGNOSE_PLUGIN_JAR="$val" ;;
    esac
  done < "$JAR_OUTPUTS_FILE"
  rm -f "$JAR_RESOLVE_INIT" "$JAR_OUTPUTS_FILE"
  if [[ -n "$JAR_RESOLVE_DIR" && ! -L "$JAR_RESOLVE_DIR" && -d "$JAR_RESOLVE_DIR" ]]; then
    rm -rf "$JAR_RESOLVE_DIR"
  fi
  JAR_RESOLVE_DIR=""
  JAR_RESOLVE_INIT=""
  JAR_OUTPUTS_FILE=""
  for jar in "$AGENT_JAR" "$GRADLE_PLUGIN_JAR" "$DIAGNOSE_PLUGIN_JAR"; do
    if [[ -z "$jar" || ! -f "$jar" || ! -s "$jar" ]]; then
      echo "Error: Gradle build did not produce ${jar:-expected JAR output}" >&2
      exit 1
    fi
  done
else
  warn "working JDK (java/javac) not found on PATH: the JVM agent, Gradle plugin and init scripts are NOT installed and the binaries embed no jars (Python-only install)."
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

CARGO_JSON_TMP="$(mktemp "$ABS_TMP_PREFIX/rewind-cargo-build.XXXXXX")"

if [[ "$HAVE_JAVA" == "true" ]]; then
  unset REWIND_SKIP_JVM_EMBED
  export REWIND_EMBED_AGENT_JAR="$AGENT_JAR"
  export REWIND_EMBED_GRADLE_PLUGIN_JAR="$GRADLE_PLUGIN_JAR"
  export REWIND_EMBED_DIAGNOSE_PLUGIN_JAR="$DIAGNOSE_PLUGIN_JAR"
else
  export REWIND_SKIP_JVM_EMBED=1
  unset REWIND_EMBED_AGENT_JAR REWIND_EMBED_GRADLE_PLUGIN_JAR REWIND_EMBED_DIAGNOSE_PLUGIN_JAR
fi

# shellcheck disable=SC2086 # word splitting of the flag lists is intended
cargo build --locked ${CARGO_PROFILE_FLAG:+$CARGO_PROFILE_FLAG} \
  --message-format=json-render-diagnostics \
  --manifest-path "$SRC_DIR/Cargo.toml" $CARGO_BIN_ARGS > "$CARGO_JSON_TMP"

BUILT_REWIND=""
BUILT_REWINDJVM=""
BUILT_REWINDPY=""
for bin in $BINS; do
  BUILT_BIN=""
  if ! BUILT_BIN="$(resolve_cargo_bin_executable "$CARGO_JSON_TMP" "$bin")" || [[ -z "$BUILT_BIN" || ! -x "$BUILT_BIN" || ! -s "$BUILT_BIN" ]]; then
    echo "Error: cargo did not produce executable for $bin${BUILT_BIN:+ ($BUILT_BIN)}" >&2
    exit 1
  fi
  case "$bin" in
    rewind) BUILT_REWIND="$BUILT_BIN" ;;
    rewindjvm) BUILT_REWINDJVM="$BUILT_BIN" ;;
    rewindpy) BUILT_REWINDPY="$BUILT_BIN" ;;
  esac
done

# Validate embedded JVM/Gradle artifacts from the freshly built binary in an
# isolated staging directory BEFORE replacing any existing binaries in BIN_DIR.
if [[ "$HAVE_JAVA" == "true" ]]; then
  EMBED_VERIFY_DIR="$(mktemp -d "$ABS_TMP_PREFIX/rewind-embed-verify.XXXXXX")"
  mkdir -p "$EMBED_VERIFY_DIR/bin" "$EMBED_VERIFY_DIR/home" "$EMBED_VERIFY_DIR/extract"
  cp "$BUILT_REWIND" "$EMBED_VERIFY_DIR/bin/rewind"
  chmod +x "$EMBED_VERIFY_DIR/bin/rewind"

  (cd "$EMBED_VERIFY_DIR" && REWIND_HOME="$EMBED_VERIFY_DIR/home" "$EMBED_VERIFY_DIR/bin/rewind" setup gradle --dir "$EMBED_VERIFY_DIR/extract" >/dev/null)
  for pair in "rewind-agent-all.jar:$AGENT_JAR" \
              "rewind-gradle-plugin.jar:$GRADLE_PLUGIN_JAR" \
              "rewind-diagnose-plugin.jar:$DIAGNOSE_PLUGIN_JAR"; do
    name="${pair%%:*}"
    built="${pair#*:}"
    if [[ ! -s "$EMBED_VERIFY_DIR/extract/lib/$name" ]] || ! cmp -s "$EMBED_VERIFY_DIR/extract/lib/$name" "$built"; then
      echo "Error: freshly built rewind binary embedded a missing or stale $name (expected match with $built); refusing to overwrite installed binaries in $BIN_DIR" >&2
      exit 1
    fi
  done
  for script in rewind-init.gradle.kts rewind-diagnose-init.gradle.kts rewind-profile-init.gradle.kts; do
    if [[ ! -s "$EMBED_VERIFY_DIR/extract/gradle/$script" ]]; then
      echo "Error: freshly built rewind binary failed to extract $script; refusing to overwrite installed binaries in $BIN_DIR" >&2
      exit 1
    fi
  done
  EMBED_STATUS_JSON="$(cd "$EMBED_VERIFY_DIR" && REWIND_HOME="$EMBED_VERIFY_DIR/home" "$EMBED_VERIFY_DIR/bin/rewind" setup gradle --status --dir "$EMBED_VERIFY_DIR/extract" --json)"
  if command -v python3 >/dev/null 2>&1; then
    if ! printf '%s' "$EMBED_STATUS_JSON" | python3 -c '
import json, sys
data = json.load(sys.stdin)
arts = data.get("artifacts") or []
sys.exit(0 if data.get("artifactsCurrent") is True and len(arts) == 6 and all(a.get("state") == "current" for a in arts) else 1)
'; then
      echo "Error: freshly built rewind binary failed embedded artifact status validation; refusing to overwrite installed binaries in $BIN_DIR" >&2
      exit 1
    fi
  elif ! printf '%s' "$EMBED_STATUS_JSON" | grep -q '"artifactsCurrent":true'; then
    echo "Error: freshly built rewind binary failed embedded artifact status validation; refusing to overwrite installed binaries in $BIN_DIR" >&2
    exit 1
  fi
  rm -rf "$EMBED_VERIFY_DIR"
  EMBED_VERIFY_DIR=""
fi

verify_bin_destinations
for bin in $BINS; do
  case "$bin" in
    rewind) BUILT_BIN="$BUILT_REWIND" ;;
    rewindjvm) BUILT_BIN="$BUILT_REWINDJVM" ;;
    rewindpy) BUILT_BIN="$BUILT_REWINDPY" ;;
  esac
  BIN_TMP="$(mktemp "$BIN_DIR/.$bin.tmp.XXXXXX")"
  cp "$BUILT_BIN" "$BIN_TMP"
  chmod +x "$BIN_TMP"
  case "$bin" in
    rewind) STAGED_REWIND_TMP="$BIN_TMP" ;;
    rewindjvm) STAGED_REWINDJVM_TMP="$BIN_TMP" ;;
    rewindpy) STAGED_REWINDPY_TMP="$BIN_TMP" ;;
  esac
  BIN_TMP=""
done

for bin in $BINS; do
  case "$bin" in
    rewind) SRC_TMP="$STAGED_REWIND_TMP" ;;
    rewindjvm) SRC_TMP="$STAGED_REWINDJVM_TMP" ;;
    rewindpy) SRC_TMP="$STAGED_REWINDPY_TMP" ;;
  esac
  mv -f "$SRC_TMP" "$BIN_DIR/$bin"
  case "$bin" in
    rewind) STAGED_REWIND_TMP="" ;;
    rewindjvm) STAGED_REWINDJVM_TMP="" ;;
    rewindpy) STAGED_REWINDPY_TMP="" ;;
  esac
  if [[ -L "$BIN_DIR/$bin" || ! -f "$BIN_DIR/$bin" || ! -x "$BIN_DIR/$bin" || ! -s "$BIN_DIR/$bin" ]]; then
    echo "Error: installed binary $BIN_DIR/$bin is not a regular executable file" >&2
    exit 1
  fi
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
#    target interpreter cannot import rewindpy itself. Only installer-owned
#    paths inside $REWIND_HOME/python are managed/replaced so unrelated files
#    there are never erased.
check_install_paths_safe
verify_rewind_home_layout
verify_python_destination_and_ownership

mkdir -p "$PY_SRC"
verify_rewind_home_layout

PY_STAGE="$(mktemp -d "$PY_SRC/.rewindpy.staging.XXXXXX")"
chmod 0755 "$PY_STAGE"
cp -R "$SRC_DIR/python/src/rewindpy" "$PY_STAGE/rewindpy"
find "$PY_STAGE/rewindpy" -name __pycache__ -type d -prune -exec rm -rf {} +

PY_TOML_TMP="$(mktemp "$PY_ROOT/.pyproject.toml.tmp.XXXXXX")"
cp "$SRC_DIR/python/pyproject.toml" "$PY_TOML_TMP"
chmod 0644 "$PY_TOML_TMP"

PY_MARKER_TMP="$(mktemp "$PY_ROOT/.rewind-installed.tmp.XXXXXX")"
{
  printf '%s\n' "$PY_OWNER_ID"
  printf 'owned=src/rewindpy\n'
  printf 'owned=pyproject.toml\n'
} > "$PY_MARKER_TMP"
chmod 0644 "$PY_MARKER_TMP"

PY_BACKUP="$(mktemp -d "$PY_ROOT/.python.backup.XXXXXX")"
chmod 0755 "$PY_BACKUP"

if [[ -e "$PY_TOML_DEST" ]]; then
  cp -p "$PY_TOML_DEST" "$PY_BACKUP/pyproject.toml"
  PY_HAD_TOML=true
fi
if [[ -e "$PY_MARKER" ]]; then
  cp -p "$PY_MARKER" "$PY_BACKUP/.rewind-installed"
  PY_HAD_MARKER=true
fi

if [[ -e "$PY_PKG_DEST" ]]; then
  PY_HAD_PKG=true
fi
PY_TXN_ACTIVE=true
if [[ "$PY_HAD_PKG" == "true" ]]; then
  if ! mv "$PY_PKG_DEST" "$PY_BACKUP/rewindpy"; then
    if [[ ! -e "$PY_BACKUP/rewindpy" ]]; then
      PY_TXN_ACTIVE=false
    fi
    echo "Error: failed to back up $PY_PKG_DEST before replacement" >&2
    exit 1
  fi
fi

if ! mv "$PY_STAGE/rewindpy" "$PY_PKG_DEST"; then
  rollback_python_transaction
  echo "Error: failed to replace $PY_PKG_DEST from staging directory" >&2
  exit 1
fi
if ! mv -f "$PY_TOML_TMP" "$PY_TOML_DEST"; then
  rollback_python_transaction
  echo "Error: failed to replace $PY_TOML_DEST from staging file" >&2
  exit 1
fi
PY_TOML_TMP=""
if ! mv -f "$PY_MARKER_TMP" "$PY_MARKER"; then
  rollback_python_transaction
  echo "Error: failed to replace $PY_MARKER from staging file" >&2
  exit 1
fi
PY_MARKER_TMP=""

PY_TXN_ACTIVE=false
rmdir "$PY_STAGE" 2>/dev/null || rm -rf "$PY_STAGE"
PY_STAGE=""
if [[ -n "$PY_BACKUP" && ! -L "$PY_BACKUP" && -d "$PY_BACKUP" && "$(canonical_path "$(dirname "$PY_BACKUP")")" == "$PY_ROOT" ]]; then
  rm -rf "$PY_BACKUP"
fi
PY_BACKUP=""
verify_rewind_home_layout
echo "Installed Python runtime to $PY_PKG_DEST"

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
  JVM_SUMMARY="  JVM/Gradle:    NOT installed (no working JDK on PATH)"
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
