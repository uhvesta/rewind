#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

MODE="sync"
if [[ $# -gt 1 ]]; then
  echo "Usage: $0 [--check]" >&2
  exit 2
elif [[ $# -eq 1 ]]; then
  case "$1" in
    --check)
      MODE="check"
      ;;
    -h|--help)
      echo "Usage: $0 [--check]"
      echo "Sync canonical skills/ and Copilot agent assets across Antigravity, Claude Code, and GitHub Copilot plugin bundles."
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      echo "Usage: $0 [--check]" >&2
      exit 2
      ;;
  esac
fi

SYNC_PAIRS=()

for skill_file in "$REPO_ROOT"/skills/*/SKILL.md; do
  [[ -f "$skill_file" ]] || continue
  skill_name="$(basename "$(dirname "$skill_file")")"
  SYNC_PAIRS+=("$skill_file|$REPO_ROOT/.agents/plugins/rewind/skills/$skill_name/SKILL.md")
  SYNC_PAIRS+=("$skill_file|$REPO_ROOT/plugins/copilot/skills/$skill_name/SKILL.md")
  SYNC_PAIRS+=("$skill_file|$REPO_ROOT/.github/skills/$skill_name/SKILL.md")
done

CANONICAL_AGENT="$REPO_ROOT/plugins/copilot/com.github.copilot/agents/rewind.agent.md"
SYNC_PAIRS+=("$CANONICAL_AGENT|$REPO_ROOT/.github/agents/rewind.agent.md")

if [[ ${#SYNC_PAIRS[@]} -eq 0 ]]; then
  echo "Error: no canonical skill or agent files found under $REPO_ROOT" >&2
  exit 1
fi

drift_found=0
checked=0

for pair in "${SYNC_PAIRS[@]}"; do
  src="${pair%%|*}"
  dst="${pair#*|}"
  rel_src="${src#"$REPO_ROOT"/}"
  rel_dst="${dst#"$REPO_ROOT"/}"

  if [[ ! -f "$src" ]]; then
    echo "Missing canonical source: $rel_src" >&2
    exit 1
  fi

  if [[ "$MODE" == "check" ]]; then
    checked=$((checked + 1))
    if [[ ! -f "$dst" ]]; then
      echo "DRIFT (missing): $rel_dst <- $rel_src" >&2
      drift_found=1
    elif ! cmp -s "$src" "$dst"; then
      echo "DRIFT (mismatch): $rel_dst != $rel_src" >&2
      drift_found=1
    fi
  else
    mkdir -p "$(dirname "$dst")"
    cp "$src" "$dst"
    echo "Synced: $rel_src -> $rel_dst"
  fi
done

if [[ "$MODE" == "check" ]]; then
  if [[ "$drift_found" -ne 0 ]]; then
    echo "Plugin asset parity check failed. Run ./scripts/sync_plugin_assets.sh to update synced copies." >&2
    exit 1
  fi
  echo "Plugin asset parity OK ($checked files verified)."
fi
