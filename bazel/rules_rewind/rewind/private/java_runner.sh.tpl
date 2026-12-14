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

find_runfiles_manifest() {
  if [[ -n "${RUNFILES_MANIFEST_FILE:-}" && -f "$RUNFILES_MANIFEST_FILE" ]]; then
    printf '%s\n' "$RUNFILES_MANIFEST_FILE"
    return 0
  fi
  if [[ -n "${RUNFILES_DIR:-}" && -f "$RUNFILES_DIR/MANIFEST" ]]; then
    printf '%s\n' "$RUNFILES_DIR/MANIFEST"
    return 0
  fi
  if [[ -n "${TEST_SRCDIR:-}" && -f "$TEST_SRCDIR/MANIFEST" ]]; then
    printf '%s\n' "$TEST_SRCDIR/MANIFEST"
    return 0
  fi
  if [[ -f "$0.runfiles_manifest" ]]; then
    printf '%s\n' "$0.runfiles_manifest"
    return 0
  fi
  if [[ -f "$0.runfiles/MANIFEST" ]]; then
    printf '%s\n' "$0.runfiles/MANIFEST"
    return 0
  fi
  local self_dir
  self_dir="$(cd "$(dirname "$0")" && pwd -P)"
  if [[ -f "$self_dir/$(basename "$0").runfiles_manifest" ]]; then
    printf '%s\n' "$self_dir/$(basename "$0").runfiles_manifest"
    return 0
  fi
  if [[ -f "$self_dir/$(basename "$0").runfiles/MANIFEST" ]]; then
    printf '%s\n' "$self_dir/$(basename "$0").runfiles/MANIFEST"
    return 0
  fi
  return 1
}

lookup_runfile_in_manifest() {
  local manifest="$1"
  local rpath="$2"
  REWIND_RLOC_KEY="$rpath" awk '
    function unesc(s,   out, i, n, c, nx) {
      if (index(s, "\\") == 0) return s
      out = ""
      n = length(s)
      i = 1
      while (i <= n) {
        c = substr(s, i, 1)
        if (c == "\\" && i < n) {
          nx = substr(s, i + 1, 1)
          if (nx == "s") out = out " "
          else if (nx == "n") out = out "\n"
          else if (nx == "b") out = out "\\"
          else out = out "\\" nx
          i += 2
        } else {
          out = out c
          i += 1
        }
      }
      return out
    }
    BEGIN {
      target = ENVIRON["REWIND_RLOC_KEY"]
      found = 0
      best_len = 0
      best_val = ""
    }
    {
      sub(/\r$/, "", $0)
      if ($0 == "") next
      if (substr($0, 1, 1) == " ") {
        rest = substr($0, 2)
        sp = index(rest, " ")
        if (sp == 0) next
        k = unesc(substr(rest, 1, sp - 1))
        v = unesc(substr(rest, sp + 1))
      } else {
        sp = index($0, " ")
        if (sp == 0) next
        k = substr($0, 1, sp - 1)
        v = substr($0, sp + 1)
      }
      if (k == target) {
        print v
        found = 1
        exit 0
      }
      if (v != "") {
        k_norm = k
        while (length(k_norm) > 1 && substr(k_norm, length(k_norm), 1) == "/") {
          k_norm = substr(k_norm, 1, length(k_norm) - 1)
        }
        lk = length(k_norm)
        if (lk > best_len && k_norm != "/" && length(target) > lk + 1 && substr(target, 1, lk) == k_norm && substr(target, lk + 1, 1) == "/") {
          best_len = lk
          best_val = v
        }
      }
    }
    END {
      if (!found) {
        if (best_len > 0) {
          v_norm = best_val
          while (length(v_norm) > 1 && substr(v_norm, length(v_norm), 1) == "/") {
            v_norm = substr(v_norm, 1, length(v_norm) - 1)
          }
          suffix = substr(target, best_len + 2)
          while (substr(suffix, 1, 1) == "/") {
            suffix = substr(suffix, 2)
          }
          if (suffix == "") {
            print v_norm
          } else if (v_norm == "/") {
            print "/" suffix
          } else {
            print v_norm "/" suffix
          }
        } else {
          exit 1
        }
      }
    }
  ' "$manifest"
}

resolve_runfile() {
  local rpath="$1"
  if [[ "${RUNFILES_MANIFEST_ONLY:-}" != "1" ]]; then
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
  fi
  local manifest mapped=""
  if manifest="$(find_runfiles_manifest)"; then
    if mapped="$(lookup_runfile_in_manifest "$manifest" "$rpath")" && [[ -n "$mapped" && -e "$mapped" ]]; then
      abs_path "$mapped"
      return 0
    fi
  fi
  echo "rewind: unable to locate runfile: $rpath" >&2
  return 1
}

REWINDJVM_BIN="$(resolve_runfile %%REWINDJVM_RLOCATION%%)"
AGENT_JAR="$(resolve_runfile %%AGENT_JAR_RLOCATION%%)"

JAVA_BIN_RLOC=%%JAVA_BIN_RLOCATION%%
JAVA_BIN_ABS=%%JAVA_BIN_ABS%%
if [[ -n "$JAVA_BIN_RLOC" ]]; then
  JAVA_BIN="$(resolve_runfile "$JAVA_BIN_RLOC")"
elif [[ -n "$JAVA_BIN_ABS" ]]; then
  if [[ ! -e "$JAVA_BIN_ABS" ]]; then
    echo "rewind: configured Java runtime executable does not exist: $JAVA_BIN_ABS" >&2
    exit 1
  fi
  JAVA_BIN="$(abs_path "$JAVA_BIN_ABS")"
else
  echo "rewind: no Java runtime configured by Bazel toolchain" >&2
  exit 1
fi
if [[ ! -x "$JAVA_BIN" || -d "$JAVA_BIN" ]]; then
  echo "rewind: resolved Java runtime executable is not executable: $JAVA_BIN" >&2
  exit 1
fi
export JAVA_HOME="$(cd "$(dirname "$JAVA_BIN")/.." && pwd -P)"
export PATH="$(dirname "$JAVA_BIN"):$PATH"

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
target=%%TARGET%%
test_filter="${TESTBRIDGE_TEST_ONLY:-${TEST_BRIDGE_TEST_ONLY:-}}"
if [[ -n "$test_filter" && "%%JUNIT%%" == "true" ]]; then
  if [[ "$test_filter" == *"#"* || "$test_filter" == *"."* ]]; then
    target="$test_filter"
  elif [[ "$target" != *"#"* ]]; then
    target="${target}#${test_filter}"
  fi
fi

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

shard_idx="$(normalize_uint_dec "TEST_SHARD_INDEX" "${TEST_SHARD_INDEX:-0}")"
total_shards="$(normalize_uint_dec "TEST_TOTAL_SHARDS" "${TEST_TOTAL_SHARDS:-1}")"
if [[ "$total_shards" == "0" ]]; then
  total_shards="1"
fi
if ! dec_le "$shard_idx" "9223372036854775807" || ! dec_le "$total_shards" "9223372036854775807"; then
  echo "rewind: shard parameters out of range" >&2
  exit 1
fi
if (( shard_idx >= total_shards )); then
  echo "rewind: TEST_SHARD_INDEX ($shard_idx) must be < TEST_TOTAL_SHARDS ($total_shards)" >&2
  exit 1
fi

if [[ -n "${TEST_SHARD_STATUS_FILE:-}" ]]; then
  touch "$TEST_SHARD_STATUS_FILE"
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
