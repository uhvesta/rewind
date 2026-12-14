#!/usr/bin/env bash
set -euo pipefail

abs_path() {
  local p="$1"
  if [[ -d "$p" ]]; then
    (cd "$p" && pwd -P)
  else
    local d b
    d="$(dirname "$p")"
    b="$(basename "$p")"
    if [[ "$b" == "." || "$b" == "/" ]]; then
      (cd "$p" && pwd -P)
    else
      printf '%s/%s\n' "$(cd "$d" && pwd -P)" "$b"
    fi
  fi
}

resolve_runfile() {
  local rpath="$1"
  if [[ -n "${RUNFILES_DIR:-}" && -e "$RUNFILES_DIR/$rpath" ]]; then
    abs_path "$RUNFILES_DIR/$rpath"
    return 0
  fi
  if [[ -n "${TEST_SRCDIR:-}" && -e "$TEST_SRCDIR/$rpath" ]]; then
    abs_path "$TEST_SRCDIR/$rpath"
    return 0
  fi
  if [[ -e "$0.runfiles/$rpath" ]]; then
    abs_path "$0.runfiles/$rpath"
    return 0
  fi
  local self_dir
  self_dir="$(cd "$(dirname "$0")" && pwd -P)"
  if [[ -e "$self_dir/$(basename "$0").runfiles/$rpath" ]]; then
    abs_path "$self_dir/$(basename "$0").runfiles/$rpath"
    return 0
  fi
  echo "rewind: unable to locate runfile: $rpath" >&2
  return 1
}

runfiles_root() {
  if [[ -n "${RUNFILES_DIR:-}" && -d "$RUNFILES_DIR" ]]; then
    abs_path "$RUNFILES_DIR"
    return 0
  fi
  if [[ -n "${TEST_SRCDIR:-}" && -d "$TEST_SRCDIR" ]]; then
    abs_path "$TEST_SRCDIR"
    return 0
  fi
  if [[ -d "$0.runfiles" ]]; then
    abs_path "$0.runfiles"
    return 0
  fi
  local self_dir
  self_dir="$(cd "$(dirname "$0")" && pwd -P)"
  if [[ -d "$self_dir/$(basename "$0").runfiles" ]]; then
    abs_path "$self_dir/$(basename "$0").runfiles"
    return 0
  fi
  echo "rewind: unable to locate runfiles root" >&2
  return 1
}

CALLER_PWD="$(pwd -P)"
RUNFILES_ROOT="$(runfiles_root)"
REWINDPY_BIN="$(resolve_runfile %%REWINDPY_RLOCATION%%)"
REWINDPY_INIT="$(resolve_runfile %%REWINDPY_INIT_RLOCATION%%)"
REWINDPY_SRC_DIR="$(cd "$(dirname "$(dirname "$REWINDPY_INIT")")" && pwd -P)"

PY_BIN_RLOC=%%PYTHON_BIN_RLOCATION%%
PY_BIN_ABS=%%PYTHON_BIN_ABS%%
if [[ -n "$PY_BIN_RLOC" ]]; then
  PYTHON_BIN="$(resolve_runfile "$PY_BIN_RLOC")"
elif [[ -n "$PY_BIN_ABS" ]]; then
  if [[ "$PY_BIN_ABS" == */* ]]; then
    PYTHON_BIN="$(abs_path "$PY_BIN_ABS")"
  else
    PYTHON_BIN="$PY_BIN_ABS"
  fi
else
  PYTHON_BIN="$(command -v python3)"
  if [[ "$PYTHON_BIN" == */* ]]; then
    PYTHON_BIN="$(abs_path "$PYTHON_BIN")"
  fi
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

normalize_uint_dec() {
  local name="$1"
  local raw="$2"
  if [[ ! "$raw" =~ ^[0-9]+$ ]]; then
    echo "rewind: $name must be a non-negative decimal integer (got: $raw)" >&2
    return 1
  fi
  local stripped="${raw#"${raw%%[!0]*}"}"
  if [[ -z "$stripped" ]]; then
    stripped="0"
  fi
  printf '%s\n' "$stripped"
}

dec_le() {
  local a="$1" b="$2"
  if (( ${#a} != ${#b} )); then
    (( ${#a} < ${#b} ))
    return $?
  fi
  [[ "$a" == "$b" || "$a" < "$b" ]]
}

dec_add() {
  local a="$1" b="$2"
  local carry=0 res=""
  while [[ -n "$a" || -n "$b" || "$carry" -gt 0 ]]; do
    local ca=0 cb=0 la=${#a} lb=${#b}
    if (( la > 9 )); then
      ca=$(( 10#${a:la-9} ))
      a="${a:0:la-9}"
    elif (( la > 0 )); then
      ca=$(( 10#$a ))
      a=""
    fi
    if (( lb > 9 )); then
      cb=$(( 10#${b:lb-9} ))
      b="${b:0:lb-9}"
    elif (( lb > 0 )); then
      cb=$(( 10#$b ))
      b=""
    fi
    local sum=$(( ca + cb + carry ))
    carry=$(( sum / 1000000000 ))
    local chunk=$(( sum % 1000000000 ))
    if [[ -n "$a" || -n "$b" || "$carry" -gt 0 ]]; then
      printf -v chunk '%09d' "$chunk"
    fi
    res="${chunk}${res}"
  done
  printf '%s\n' "${res:-0}"
}

dec_mul() {
  local a="$1" b="$2"
  if [[ "$a" == "0" || "$b" == "0" ]]; then
    printf '0\n'
    return 0
  fi
  local -a da=() db=() prod=()
  local tmp="$a"
  while [[ -n "$tmp" ]]; do
    local len=${#tmp}
    if (( len > 4 )); then
      da+=("$(( 10#${tmp:len-4} ))")
      tmp="${tmp:0:len-4}"
    else
      da+=("$(( 10#$tmp ))")
      tmp=""
    fi
  done
  tmp="$b"
  while [[ -n "$tmp" ]]; do
    local len=${#tmp}
    if (( len > 4 )); then
      db+=("$(( 10#${tmp:len-4} ))")
      tmp="${tmp:0:len-4}"
    else
      db+=("$(( 10#$tmp ))")
      tmp=""
    fi
  done
  local na=${#da[@]} nb=${#db[@]}
  local total=$(( na + nb ))
  local i j
  for (( i = 0; i < total; i++ )); do
    prod[$i]=0
  done
  for (( i = 0; i < na; i++ )); do
    local carry=0
    local av=${da[$i]}
    for (( j = 0; j < nb; j++ )); do
      local cur=$(( prod[i + j] + av * db[j] + carry ))
      prod[i + j]=$(( cur % 10000 ))
      carry=$(( cur / 10000 ))
    done
    if (( carry > 0 )); then
      prod[i + nb]=$(( prod[i + nb] + carry ))
    fi
  done
  local top=$(( total - 1 ))
  while (( top > 0 && prod[top] == 0 )); do
    top=$(( top - 1 ))
  done
  local res="${prod[$top]}"
  for (( i = top - 1; i >= 0; i-- )); do
    local c
    printf -v c '%04d' "${prod[$i]}"
    res="${res}${c}"
  done
  printf '%s\n' "$res"
}

u64_from_dec() {
  local d="$1"
  local hi=0 lo=0
  local pos=0 len=${#d}
  while (( pos < len )); do
    local take=$(( len - pos ))
    if (( take > 8 )); then
      take=8
    fi
    local pow=100000000
    if (( take < 8 )); then
      local k
      pow=1
      for (( k = 0; k < take; k++ )); do
        pow=$(( pow * 10 ))
      done
    fi
    local chunk=$(( 10#${d:pos:take} ))
    local new_lo=$(( lo * pow + chunk ))
    local carry=$(( new_lo >> 32 ))
    lo=$(( new_lo & 0xFFFFFFFF ))
    hi=$(( (hi * pow + carry) & 0xFFFFFFFF ))
    pos=$(( pos + take ))
  done
  printf '%d %d\n' "$hi" "$lo"
}

u64_to_dec() {
  local hi="$1" lo="$2"
  local rem_hi=$(( hi % 1000000000 ))
  local q_hi=$(( hi / 1000000000 ))
  local mid=$(( rem_hi * 4294967296 + lo ))
  local q_lo=$(( mid / 1000000000 ))
  local d0=$(( mid % 1000000000 ))
  local top=$(( q_hi * 4294967296 + q_lo ))
  if (( top == 0 )); then
    printf '%d\n' "$d0"
  else
    printf '%d%09d\n' "$top" "$d0"
  fi
}

u64_add_dec() {
  local a="$1" b="$2"
  local ahi alo bhi blo
  read -r ahi alo <<<"$(u64_from_dec "$a")"
  read -r bhi blo <<<"$(u64_from_dec "$b")"
  local sum_lo=$(( alo + blo ))
  local c=$(( sum_lo >> 32 ))
  local out_lo=$(( sum_lo & 0xFFFFFFFF ))
  local out_hi=$(( (ahi + bhi + c) & 0xFFFFFFFF ))
  u64_to_dec "$out_hi" "$out_lo"
}

base_seed="$(normalize_uint_dec "seed" "${REWIND_SEED:-%%SEED%%}")"
if ! dec_le "$base_seed" "18446744073709551615"; then
  echo "rewind: seed exceeds u64 max (got: $base_seed)" >&2
  exit 1
fi
total_seeds="$(normalize_uint_dec "effective total seeds" "%%SEEDS%%")"
if [[ "$total_seeds" == "0" ]] || ! dec_le "$total_seeds" "9223372036854775807"; then
  echo "rewind: effective total seeds must be in 1..INT64_MAX (got: $total_seeds)" >&2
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

run_number="$(normalize_uint_dec "TEST_RUN_NUMBER" "${TEST_RUN_NUMBER:-1}")"
if [[ "$run_number" == "0" ]]; then
  run_number="1"
fi
if ! dec_le "$run_number" "9223372036854775807"; then
  echo "rewind: TEST_RUN_NUMBER out of range (got: $run_number)" >&2
  exit 1
fi
if (( run_number > 1 )); then
  run_offset="$(dec_mul "$(( run_number - 1 ))" "$total_seeds")"
else
  run_offset="0"
fi

if [[ -n "${TEST_SHARD_STATUS_FILE:-}" ]]; then
  shard_status_file="$TEST_SHARD_STATUS_FILE"
  if [[ "$shard_status_file" != /* ]]; then
    shard_status_file="$CALLER_PWD/$shard_status_file"
  fi
  touch "$shard_status_file"
fi

shard_idx="$(normalize_uint_dec "TEST_SHARD_INDEX" "${TEST_SHARD_INDEX:-0}")"
total_shards="$(normalize_uint_dec "TEST_TOTAL_SHARDS" "${TEST_TOTAL_SHARDS:-1}")"
if [[ "$total_shards" == "0" ]]; then
  total_shards="1"
fi
if ! dec_le "$shard_idx" "9223372036854775807" || ! dec_le "$total_shards" "9223372036854775807"; then
  echo "rewind: shard parameters out of range" >&2
  exit 1
fi
if (( total_shards > 1 )); then
  q=$(( total_seeds / total_shards ))
  r=$(( total_seeds % total_shards ))
  if (( shard_idx < r )); then
    effective_seeds=$(( q + 1 ))
    shard_offset="$(dec_mul "$shard_idx" "$(( q + 1 ))")"
  else
    effective_seeds=$q
    shard_part1="$(dec_mul "$r" "$(( q + 1 ))")"
    shard_part2="$(dec_mul "$(( shard_idx - r ))" "$q")"
    shard_offset="$(dec_add "$shard_part1" "$shard_part2")"
  fi
else
  effective_seeds=$total_seeds
  shard_offset="0"
fi

total_offset="$(dec_add "$run_offset" "$shard_offset")"
if [[ "$total_offset" == "0" ]]; then
  effective_seed="$base_seed"
else
  effective_seed="$(u64_add_dec "$base_seed" "$total_offset")"
fi

xml_out="${XML_OUTPUT_FILE:-}"
if [[ -n "$xml_out" && "$xml_out" != /* ]]; then
  xml_out="$CALLER_PWD/$xml_out"
fi

if (( effective_seeds <= 0 )); then
  if [[ -n "$xml_out" ]]; then
    mkdir -p "$(dirname "$xml_out")"
    printf '<?xml version="1.0" encoding="UTF-8"?>\n<testsuites/>\n' > "$xml_out"
  fi
  exit 0
fi

store_dir="${REWIND_STORE_DIR:-${TEST_TMPDIR:-${TMPDIR:-/tmp}}/rewind-runs}"
if [[ "$store_dir" != /* ]]; then
  store_dir="$CALLER_PWD/$store_dir"
fi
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

if [[ -n "$xml_out" ]]; then
  mkdir -p "$(dirname "$xml_out")"
  cmd+=(--junit-xml "$xml_out")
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
  undecl_dir="$TEST_UNDECLARED_OUTPUTS_DIR"
  if [[ "$undecl_dir" != /* ]]; then
    undecl_dir="$CALLER_PWD/$undecl_dir"
  fi
  dest_runs="$undecl_dir/rewind/runs"
  if [[ "$store_dir" != "$dest_runs" ]]; then
    mkdir -p "$dest_runs"
    cp -R "$store_dir/." "$dest_runs/"
  fi
fi

exit "$rc"
