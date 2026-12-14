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

REWINDJVM_BIN="$(resolve_runfile %%REWINDJVM_RLOCATION%%)"
AGENT_JAR="$(resolve_runfile %%AGENT_JAR_RLOCATION%%)"

JAVA_BIN_RLOC=%%JAVA_BIN_RLOCATION%%
if [[ -n "$JAVA_BIN_RLOC" ]]; then
  JAVA_BIN="$(resolve_runfile "$JAVA_BIN_RLOC")"
  export JAVA_HOME="$(cd "$(dirname "$JAVA_BIN")/.." && pwd)"
  export PATH="$(dirname "$JAVA_BIN"):$PATH"
fi

CLASSPATH=""
classpath_rlocs=(%%CLASSPATH_RLOCATIONS%%)
if (( ${#classpath_rlocs[@]} > 0 )); then
  for jar_rpath in "${classpath_rlocs[@]}"; do
    if [[ -n "$jar_rpath" ]]; then
      jar_abs="$(resolve_runfile "$jar_rpath")"
      if [[ -z "$CLASSPATH" ]]; then
        CLASSPATH="$jar_abs"
      else
        CLASSPATH="$CLASSPATH:$jar_abs"
      fi
    fi
  done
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
target=%%TARGET%%
test_filter="${TESTBRIDGE_TEST_ONLY:-${TEST_BRIDGE_TEST_ONLY:-}}"
if [[ -n "$test_filter" && "%%JUNIT%%" == "true" ]]; then
  if [[ "$test_filter" == *"#"* || "$test_filter" == *"."* ]]; then
    target="$test_filter"
  elif [[ "$target" != *"#"* ]]; then
    target="${target}#${test_filter}"
  fi
fi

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
  "$REWINDJVM_BIN" check
  --agent-jar "$AGENT_JAR"
  --cp "$CLASSPATH"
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

if [[ "%%JUNIT%%" == "true" ]]; then
  cmd+=(--junit)
fi

jvm_args=(%%JVM_ARGS%%)
if (( ${#jvm_args[@]} > 0 )); then
  for jarg in "${jvm_args[@]}"; do
    if [[ -n "$jarg" ]]; then
      cmd+=("--jvm-arg=$jarg")
    fi
  done
fi

if [[ -n "${XML_OUTPUT_FILE:-}" ]]; then
  mkdir -p "$(dirname "$XML_OUTPUT_FILE")"
  cmd+=(--junit-xml "$XML_OUTPUT_FILE")
fi

cmd+=("$target")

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
