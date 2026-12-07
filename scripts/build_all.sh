#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

echo "==> Verifying plugin skill/agent parity..."
"$REPO_ROOT/scripts/sync_plugin_assets.sh" --check

echo "==> Building Rust workspace (release)..."
(cd "$REPO_ROOT" && cargo build --release --workspace)

echo "==> Building Java agent and Gradle plugin (build + shadowJar)..."
(cd "$REPO_ROOT/java" && ./gradlew build shadowJar)

echo "==> Build artifacts ready:"
echo "  - $REPO_ROOT/target/release/rewindjvm"
echo "  - $REPO_ROOT/target/release/rewindpy"
echo "  - $REPO_ROOT/java/rewind-agent/build/libs/rewind-agent-all.jar"
