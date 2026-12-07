#!/usr/bin/env bash
set -euo pipefail

REPO_URL="${REWIND_REPO_URL:-https://github.com/uhvesta/rewind.git}"
REWIND_HOME="${REWIND_HOME:-$HOME/.rewind}"
BIN_DIR="${REWIND_BIN_DIR:-$HOME/.local/bin}"
INSTALL_PLUGINS=false
TMP_DIR=""

for arg in "$@"; do
  case "$arg" in
    --with-plugins) INSTALL_PLUGINS=true ;;
    -h|--help)
      cat <<'EOF'
Usage: install.sh [--with-plugins]

Installs Rewind CLIs (rewindjvm, rewindpy, rewind-mcp), the JVM agent jar,
the Gradle plugin + init script, and the Python runtime into:
  REWIND_HOME   (default: ~/.rewind)
  REWIND_BIN_DIR (default: ~/.local/bin)

Options:
  --with-plugins   Also install plugins for installed CLIs (claude, copilot, agy)
EOF
      exit 0
      ;;
  esac
done

cleanup() {
  if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup EXIT

SCRIPT_DIR=""
if [[ -n "${BASH_SOURCE[0]:-}" && -f "${BASH_SOURCE[0]}" ]]; then
  SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fi

if [[ -n "$SCRIPT_DIR" && -f "$SCRIPT_DIR/Cargo.toml" && -d "$SCRIPT_DIR/crates/rewind-core" ]]; then
  SRC_DIR="$SCRIPT_DIR"
else
  TMP_DIR="$(mktemp -d)"
  echo "Cloning $REPO_URL..."
  git clone --depth 1 "$REPO_URL" "$TMP_DIR" >/dev/null
  SRC_DIR="$TMP_DIR"
fi

if ! command -v cargo >/dev/null 2>&1; then
  echo "Error: cargo is required (install Rust via https://rustup.rs)" >&2
  exit 1
fi

mkdir -p "$BIN_DIR" "$REWIND_HOME/lib" "$REWIND_HOME/gradle" "$REWIND_HOME/python"

echo "Building Rust CLIs (rewindjvm, rewindpy, rewind-mcp)..."
cargo build --release --manifest-path "$SRC_DIR/Cargo.toml" \
  --bin rewindjvm --bin rewindpy --bin rewind-mcp

for bin in rewindjvm rewindpy rewind-mcp; do
  cp "$SRC_DIR/target/release/$bin" "$BIN_DIR/$bin"
  chmod +x "$BIN_DIR/$bin"
  echo "Installed $BIN_DIR/$bin"
done

if command -v java >/dev/null 2>&1; then
  echo "Building JVM agent jar & Gradle plugin..."
  (cd "$SRC_DIR/java" && ./gradlew :rewind-agent:shadowJar :rewind-gradle-plugin:jar --no-daemon --console=plain -q)
  cp "$SRC_DIR/java/rewind-agent/build/libs/rewind-agent-all.jar" "$REWIND_HOME/lib/rewind-agent-all.jar"
  cp "$SRC_DIR/java/rewind-gradle-plugin/build/libs/rewind-gradle-plugin-0.1.0.jar" "$REWIND_HOME/lib/rewind-gradle-plugin.jar"
  cp "$SRC_DIR/java/rewind-gradle-plugin/src/main/resources/rewind-init.gradle.kts" "$REWIND_HOME/gradle/rewind-init.gradle.kts"
  echo "Installed $REWIND_HOME/lib/rewind-agent-all.jar"
  echo "Installed $REWIND_HOME/lib/rewind-gradle-plugin.jar"
  echo "Installed $REWIND_HOME/gradle/rewind-init.gradle.kts"
else
  echo "Warning: java not found on PATH; skipped JVM agent & Gradle plugin build." >&2
fi

cp -R "$SRC_DIR/python/." "$REWIND_HOME/python/"
echo "Installed Python runtime to $REWIND_HOME/python"

cat > "$REWIND_HOME/env.sh" <<EOF
export REWIND_HOME="$REWIND_HOME"
export REWIND_AGENT_JAR="$REWIND_HOME/lib/rewind-agent-all.jar"
export REWIND_PLUGIN_JAR="$REWIND_HOME/lib/rewind-gradle-plugin.jar"
export REWIND_INIT_SCRIPT="$REWIND_HOME/gradle/rewind-init.gradle.kts"
case ":\$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) export PATH="$BIN_DIR:\$PATH" ;;
esac
EOF

if [[ "$INSTALL_PLUGINS" == "true" ]]; then
  if command -v claude >/dev/null 2>&1; then
    claude plugin marketplace add uhvesta/rewind || true
    claude plugin install rewind@rewind || true
  fi
  if command -v copilot >/dev/null 2>&1; then
    copilot plugin marketplace add uhvesta/rewind || true
    copilot plugin install rewind@rewind || true
  fi
  if command -v agy >/dev/null 2>&1; then
    agy plugin link rewind "$REPO_URL" || true
    agy plugin install rewind@rewind || true
  fi
fi

cat <<EOF

Rewind installed!

  Binaries:      $BIN_DIR/{rewindjvm,rewindpy,rewind-mcp}
  JVM Agent:     $REWIND_HOME/lib/rewind-agent-all.jar
  Gradle Plugin: $REWIND_HOME/lib/rewind-gradle-plugin.jar
  Gradle Init:   $REWIND_HOME/gradle/rewind-init.gradle.kts

Add to your shell profile (~/.zshrc or ~/.bashrc):
  source "$REWIND_HOME/env.sh"

Use on any Gradle project with zero build edits:
  ./gradlew -I "$REWIND_HOME/gradle/rewind-init.gradle.kts" rewindCheck -Prewind.test=com.example.MyTest#myTest
  ./gradlew -I "$REWIND_HOME/gradle/rewind-init.gradle.kts" build --rerun-tasks -Prewind.taskOrderSeed=42
EOF
