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

REWINDJVM_BIN="$(resolve_runfile "%%REWINDJVM_RLOCATION%%")"
AGENT_JAR="$(resolve_runfile "%%AGENT_JAR_RLOCATION%%")"

JAVA_BIN_RLOC="%%JAVA_BIN_RLOCATION%%"
if [[ -n "$JAVA_BIN_RLOC" ]]; then
  JAVA_BIN="$(resolve_runfile "$JAVA_BIN_RLOC")"
  export JAVA_HOME="$(cd "$(dirname "$JAVA_BIN")/.." && pwd)"
  export PATH="$(dirname "$JAVA_BIN"):$PATH"
fi

CLASSPATH=""
for jar_rpath in %%CLASSPATH_RLOCATIONS%%; do
  jar_abs="$(resolve_runfile "$jar_rpath")"
  if [[ -z "$CLASSPATH" ]]; then
    CLASSPATH="$jar_abs"
  else
    CLASSPATH="$CLASSPATH:$jar_abs"
  fi
done

base_seed="${REWIND_SEED:-%%SEED%%}"
total_seeds="%%SEEDS%%"
strategy="${REWIND_STRATEGY:-%%STRATEGY%%}"
depth="${REWIND_DEPTH:-%%DEPTH%%}"
max_steps="%%MAX_STEPS%%"
timeout_virtual="%%TIMEOUT_VIRTUAL%%"
keep_passing="%%KEEP_PASSING%%"
target="%%TARGET%%"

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

if [[ -n "${TEST_UNDECLARED_OUTPUTS_DIR:-}" ]]; then
  store_dir="$TEST_UNDECLARED_OUTPUTS_DIR/rewind/runs"
elif [[ -n "${REWIND_STORE_DIR:-}" ]]; then
  store_dir="$REWIND_STORE_DIR"
else
  store_dir="${TEST_TMPDIR:-${TMPDIR:-/tmp}}/rewind-runs"
fi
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

for jarg in %%JVM_ARGS%%; do
  cmd+=(--jvm-arg "$jarg")
done

if [[ -n "${XML_OUTPUT_FILE:-}" ]]; then
  mkdir -p "$(dirname "$XML_OUTPUT_FILE")"
  cmd+=(--junit-xml "$XML_OUTPUT_FILE")
fi

cmd+=("$target")

exec "${cmd[@]}" "$@"
