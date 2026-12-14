#!/usr/bin/env bash
set -euo pipefail

resolve_runfile() {
  local rpath="$1"
  if [[ -n "${RUNFILES_DIR:-}" && -e "$RUNFILES_DIR/$rpath" ]]; then
    printf '%s\n' "$RUNFILES_DIR/$rpath"
    return 0
  fi
  if [[ -n "${TEST_SRCDIR:-}" && -e "$TEST_SRCDIR/$rpath" ]]; then
    printf '%s\n' "$TEST_SRCDIR/$rpath"
    return 0
  fi
  if [[ -e "$0.runfiles/$rpath" ]]; then
    printf '%s\n' "$0.runfiles/$rpath"
    return 0
  fi
  local self_dir
  self_dir="$(cd "$(dirname "$0")" && pwd)"
  if [[ -e "$self_dir/$(basename "$0").runfiles/$rpath" ]]; then
    printf '%s\n' "$self_dir/$(basename "$0").runfiles/$rpath"
    return 0
  fi
  echo "rewind: unable to locate runfile: $rpath" >&2
  return 1
}

runfiles_root() {
  if [[ -n "${RUNFILES_DIR:-}" && -d "$RUNFILES_DIR" ]]; then
    printf '%s\n' "$RUNFILES_DIR"
    return 0
  fi
  if [[ -n "${TEST_SRCDIR:-}" && -d "$TEST_SRCDIR" ]]; then
    printf '%s\n' "$TEST_SRCDIR"
    return 0
  fi
  if [[ -d "$0.runfiles" ]]; then
    printf '%s\n' "$0.runfiles"
    return 0
  fi
  local self_dir
  self_dir="$(cd "$(dirname "$0")" && pwd)"
  if [[ -d "$self_dir/$(basename "$0").runfiles" ]]; then
    printf '%s\n' "$self_dir/$(basename "$0").runfiles"
    return 0
  fi
  echo "rewind: unable to locate runfiles root" >&2
  return 1
}

RUNFILES_ROOT="$(runfiles_root)"
REWINDPY_BIN="$(resolve_runfile %%REWINDPY_RLOCATION%%)"
REWINDPY_INIT="$(resolve_runfile %%REWINDPY_INIT_RLOCATION%%)"
REWINDPY_SRC_DIR="$(cd "$(dirname "$(dirname "$REWINDPY_INIT")")" && pwd)"

PY_BIN_RLOC=%%PYTHON_BIN_RLOCATION%%
PY_BIN_ABS=%%PYTHON_BIN_ABS%%
if [[ -n "$PY_BIN_RLOC" ]]; then
  PYTHON_BIN="$(resolve_runfile "$PY_BIN_RLOC")"
elif [[ -n "$PY_BIN_ABS" ]]; then
  PYTHON_BIN="$PY_BIN_ABS"
else
  PYTHON_BIN="$(command -v python3)"
fi

WORKSPACE_NAME=%%WORKSPACE_NAME%%
MAIN_ROOT="$RUNFILES_ROOT/$WORKSPACE_NAME"
if [[ -d "$MAIN_ROOT" ]]; then
  cd "$MAIN_ROOT"
fi

extra_pp="$REWINDPY_SRC_DIR"
if [[ -d "$MAIN_ROOT" ]]; then
  extra_pp="$extra_pp:$MAIN_ROOT"
fi
imports_paths=(%%IMPORTS_PATHS%%)
if (( ${#imports_paths[@]} > 0 )); then
  for imp in "${imports_paths[@]}"; do
    if [[ -n "$imp" ]]; then
      if [[ -d "$RUNFILES_ROOT/$imp" ]]; then
        extra_pp="$extra_pp:$RUNFILES_ROOT/$imp"
      elif [[ -d "$MAIN_ROOT/$imp" ]]; then
        extra_pp="$extra_pp:$MAIN_ROOT/$imp"
      fi
    fi
  done
fi
if [[ -n "${PYTHONPATH:-}" ]]; then
  export PYTHONPATH="$extra_pp:$PYTHONPATH"
else
  export PYTHONPATH="$extra_pp"
fi

target=%%TARGET%%
pkg_prefix=%%PACKAGE_NAME%%
test_filter="${TESTBRIDGE_TEST_ONLY:-${TEST_BRIDGE_TEST_ONLY:-}}"
if [[ -n "$test_filter" && "$test_filter" == *"::"* ]]; then
  target="$test_filter"
fi
target_file="${target%%::*}"
if [[ -n "$pkg_prefix" && ! -e "$target_file" && -e "$pkg_prefix/$target_file" ]]; then
  if [[ "$target" == *"::"* ]]; then
    target="$pkg_prefix/${target}"
  else
    target="$pkg_prefix/$target_file"
  fi
fi

base_seed="${REWIND_SEED:-%%SEED%%}"
total_seeds="%%SEEDS%%"
if [[ ! "$total_seeds" =~ ^-?[0-9]+$ ]] || (( total_seeds <= 0 )); then
  echo "rewind: effective total seeds must be > 0 (got: $total_seeds)" >&2
  exit 1
fi
default_strategy=%%STRATEGY%%
strategy="${REWIND_STRATEGY:-$default_strategy}"
depth="${REWIND_DEPTH:-%%DEPTH%%}"
max_steps="%%MAX_STEPS%%"
timeout_virtual=%%TIMEOUT_VIRTUAL%%
keep_passing="%%KEEP_PASSING%%"
runner_mode=%%RUNNER_MODE%%
preempt_on=%%PREEMPT_ON%%

run_number="${TEST_RUN_NUMBER:-1}"
if [[ -z "$run_number" || "$run_number" -lt 1 ]]; then
  run_number=1
fi
run_base_seed=$(( base_seed + (run_number - 1) * total_seeds ))

if [[ -n "${TEST_SHARD_STATUS_FILE:-}" ]]; then
  touch "$TEST_SHARD_STATUS_FILE"
fi

shard_idx="${TEST_SHARD_INDEX:-0}"
total_shards="${TEST_TOTAL_SHARDS:-1}"
if [[ -n "$total_shards" && "$total_shards" -gt 1 ]]; then
  q=$(( total_seeds / total_shards ))
  r=$(( total_seeds % total_shards ))
  if (( shard_idx < r )); then
    effective_seeds=$(( q + 1 ))
    shard_offset=$(( shard_idx * (q + 1) ))
  else
    effective_seeds=$q
    shard_offset=$(( r * (q + 1) + (shard_idx - r) * q ))
  fi
  effective_seed=$(( run_base_seed + shard_offset ))
else
  effective_seeds=$total_seeds
  effective_seed=$run_base_seed
fi

if (( effective_seeds <= 0 )); then
  if [[ -n "${XML_OUTPUT_FILE:-}" ]]; then
    mkdir -p "$(dirname "$XML_OUTPUT_FILE")"
    printf '<?xml version="1.0" encoding="UTF-8"?>\n<testsuites/>\n' > "$XML_OUTPUT_FILE"
  fi
  exit 0
fi

store_dir="${REWIND_STORE_DIR:-${TEST_TMPDIR:-${TMPDIR:-/tmp}}/rewind-runs}"
mkdir -p "$store_dir"

cmd=(
  "$REWINDPY_BIN" check
  --python "$PYTHON_BIN"
  --runner "$runner_mode"
  --preempt-on "$preempt_on"
  --seeds "$effective_seeds"
  --seed "$effective_seed"
  --strategy "$strategy"
  --depth "$depth"
  --max-steps "$max_steps"
  --timeout-virtual "$timeout_virtual"
  --keep-passing "$keep_passing"
  --store "$store_dir"
)

if [[ "%%DEBUG%%" == "true" ]]; then
  cmd+=(--debug)
fi

if [[ -n "${XML_OUTPUT_FILE:-}" ]]; then
  mkdir -p "$(dirname "$XML_OUTPUT_FILE")"
  cmd+=(--junit-xml "$XML_OUTPUT_FILE")
fi

if [[ -n "$test_filter" && "$test_filter" != *"::"* ]]; then
  if [[ "$runner_mode" == "unittest" ]]; then
    if [[ "$target" != *"::"* ]]; then
      target="${target}::${test_filter}"
    fi
    cmd+=("$target")
  elif [[ "$runner_mode" == "script" ]]; then
    cmd+=("$target")
  else
    cmd+=(-- "$target" -k "$test_filter")
  fi
else
  cmd+=("$target")
fi

rc=0
"${cmd[@]}" "$@" || rc=$?

if (( rc != 0 )) && [[ -n "${TEST_UNDECLARED_OUTPUTS_DIR:-}" && -d "$store_dir" ]]; then
  dest_runs="$TEST_UNDECLARED_OUTPUTS_DIR/rewind/runs"
  if [[ "$store_dir" != "$dest_runs" ]]; then
    mkdir -p "$dest_runs"
    cp -R "$store_dir/." "$dest_runs/"
  fi
fi

exit "$rc"
