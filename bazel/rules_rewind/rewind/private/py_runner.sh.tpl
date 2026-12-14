#!/usr/bin/env bash
set -euo pipefail

abs_path() {
  local p="$1"
  if [[ -d "$p" ]]; then
    (cd -- "$p" && pwd -P)
  else
    local d b
    d="$(dirname -- "$p")"
    b="$(basename -- "$p")"
    if [[ "$b" == "." || "$b" == "/" ]]; then
      (cd -- "$p" && pwd -P)
    else
      printf '%s/%s\n' "$(cd -- "$d" && pwd -P)" "$b"
    fi
  fi
}

MANIFEST_RUNFILES_ROOT=""
cleanup() {
  if [[ -n "$MANIFEST_RUNFILES_ROOT" && -d "$MANIFEST_RUNFILES_ROOT" ]]; then
    rm -rf "$MANIFEST_RUNFILES_ROOT"
  fi
}
trap cleanup EXIT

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

find_physical_runfiles_root() {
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
  return 1
}

unescape_manifest_field() {
  local s="$1"
  if [[ "$s" != *\\* ]]; then
    printf '%s' "$s"
    return 0
  fi
  local out="" i=0 len=${#s} ch next
  while (( i < len )); do
    ch="${s:i:1}"
    if [[ "$ch" == "\\" && $(( i + 1 )) -lt len ]]; then
      next="${s:i+1:1}"
      case "$next" in
        s) out+=" " ;;
        n) out+=$'\n' ;;
        b) out+="\\" ;;
        *) out+="\\$next" ;;
      esac
      i=$(( i + 2 ))
    else
      out+="$ch"
      i=$(( i + 1 ))
    fi
  done
  printf '%s' "$out"
}

populate_dir_from_src_bash() {
  local dst_dir="$1" src_dir="$2" depth="${3:-0}"
  if (( depth > 32 )); then
    return 0
  fi
  local -a entries=()
  local entry name child_dst
  while IFS= read -r -d '' entry; do
    entries+=("$entry")
  done < <(
    shopt -s dotglob nullglob
    for entry in "$src_dir"/*; do
      printf '%s\0' "$entry"
    done
  )
  if (( ${#entries[@]} == 0 )); then
    return 0
  fi
  for entry in "${entries[@]}"; do
    name="${entry##*/}"
    child_dst="$dst_dir/$name"
    if [[ -e "$child_dst" || -L "$child_dst" ]]; then
      if [[ -d "$child_dst" && ! -L "$child_dst" && -d "$entry" && ! -L "$entry" ]]; then
        populate_dir_from_src_bash "$child_dst" "$entry" $(( depth + 1 ))
      fi
    else
      ln -s "$entry" "$child_dst"
    fi
  done
}

materialize_symlink_dir_bash() {
  local cur="$1"
  [[ -d "$cur" ]] || return 1
  local raw_target link_target tmp_dir entry
  raw_target="$(readlink "$cur")" || return 1
  if [[ "$raw_target" == /* ]]; then
    link_target="$raw_target"
  else
    link_target="$(dirname "$cur")/$raw_target"
  fi
  tmp_dir="$(mktemp -d "$(dirname "$cur")/.rewind-dir.XXXXXX")" || return 1
  if ! (
    shopt -s dotglob nullglob
    for entry in "$link_target"/*; do
      ln -s "$entry" "$tmp_dir/${entry##*/}" || exit 1
    done
  ); then
    rm -rf "$tmp_dir"
    return 1
  fi
  if ! rm -f "$cur" || ! mv "$tmp_dir" "$cur"; then
    rm -rf "$tmp_dir"
    return 1
  fi
  return 0
}

ensure_local_dir_bash() {
  local cur="$MANIFEST_RUNFILES_ROOT"
  local part
  for part in "$@"; do
    cur="$cur/$part"
    if [[ -L "$cur" ]]; then
      materialize_symlink_dir_bash "$cur" || return 1
    elif [[ -e "$cur" ]]; then
      [[ -d "$cur" ]] || return 1
    else
      mkdir "$cur" || return 1
    fi
  done
  return 0
}

materialize_manifest_runfiles() {
  local manifest="$1"
  local py_helper="${2:-}"
  local raw_runfiles_root
  raw_runfiles_root="$(mktemp -d "${TEST_TMPDIR:-${TMPDIR:-/tmp}}/rewind-runfiles.XXXXXX")"
  MANIFEST_RUNFILES_ROOT="$(abs_path "$raw_runfiles_root")"

  if [[ -n "$py_helper" ]]; then
    local py_ok
    py_ok="$("$py_helper" -c 'import os,shutil,sys,tempfile; print("OK")' 2>/dev/null || true)"
    if [[ "$py_ok" == "OK" ]]; then
      "$py_helper" - "$manifest" "$MANIFEST_RUNFILES_ROOT" "$CALLER_PWD" <<'PYEOF'
import os
import shutil
import sys
import tempfile

manifest_path, root, caller_pwd = sys.argv[1], sys.argv[2], sys.argv[3]

def unesc(s: str) -> str:
    if "\\" not in s:
        return s
    out = []
    i = 0
    n = len(s)
    while i < n:
        ch = s[i]
        if ch == "\\" and i + 1 < n:
            nx = s[i + 1]
            if nx == "s":
                out.append(" ")
            elif nx == "n":
                out.append("\n")
            elif nx == "b":
                out.append("\\")
            else:
                out.append("\\" + nx)
            i += 2
        else:
            out.append(ch)
            i += 1
    return "".join(out)

def resolve_src(val: str) -> str:
    return val if os.path.isabs(val) else os.path.abspath(os.path.join(caller_pwd, val))

def populate_dir_from_src(dst_dir: str, src_dir: str, seen_dirs: set) -> None:
    try:
        st = os.stat(src_dir)
    except OSError:
        return
    key_id = (st.st_dev, st.st_ino)
    if key_id in seen_dirs:
        return
    seen_dirs.add(key_id)
    try:
        names = os.listdir(src_dir)
    except OSError:
        seen_dirs.remove(key_id)
        return
    for name in names:
        child_src = os.path.join(src_dir, name)
        child_dst = os.path.join(dst_dir, name)
        if os.path.lexists(child_dst):
            if os.path.isdir(child_dst) and not os.path.islink(child_dst) and os.path.isdir(child_src):
                populate_dir_from_src(child_dst, child_src, seen_dirs)
        else:
            os.symlink(child_src, child_dst)
    seen_dirs.remove(key_id)

def materialize_symlink_dir(cur: str) -> bool:
    if not os.path.isdir(cur):
        return False
    raw_target = os.readlink(cur)
    link_target = (
        raw_target
        if os.path.isabs(raw_target)
        else os.path.abspath(os.path.join(os.path.dirname(cur), raw_target))
    )
    try:
        entries = os.listdir(link_target)
    except OSError:
        return False
    tmp_dir = tempfile.mkdtemp(dir=os.path.dirname(cur), prefix=".rewind-dir.")
    try:
        for name in entries:
            os.symlink(os.path.join(link_target, name), os.path.join(tmp_dir, name))
        os.unlink(cur)
        os.rename(tmp_dir, cur)
    except OSError:
        shutil.rmtree(tmp_dir, ignore_errors=True)
        return False
    return True

def ensure_local_dir(rel_parts: list, real_dirs: set) -> bool:
    cur = root
    for part in rel_parts:
        cur = os.path.join(cur, part)
        if cur in real_dirs:
            continue
        if os.path.islink(cur):
            if not materialize_symlink_dir(cur):
                return False
            real_dirs.add(cur)
        elif os.path.lexists(cur):
            if not os.path.isdir(cur):
                return False
            real_dirs.add(cur)
        else:
            os.mkdir(cur)
            real_dirs.add(cur)
    return True

real_dirs = set()
with open(manifest_path, "r", encoding="utf-8", errors="surrogateescape") as fh:
    for raw in fh:
        line = raw.rstrip("\r\n")
        if not line:
            continue
        if line.startswith(" "):
            rest = line[1:]
            sp = rest.find(" ")
            if sp <= 0:
                continue
            key = unesc(rest[:sp])
            val = unesc(rest[sp + 1:])
        else:
            sp = line.find(" ")
            if sp <= 0:
                continue
            key = line[:sp]
            val = line[sp + 1:]
        if not key or key.startswith("/") or "\0" in key:
            continue
        parts = [p for p in key.split("/") if p and p != "."]
        if not parts or any(p == ".." for p in parts):
            continue
        if len(parts) > 1 and not ensure_local_dir(parts[:-1], real_dirs):
            continue
        dst = os.path.join(root, *parts)
        if os.path.lexists(dst):
            if val and os.path.isdir(dst) and not os.path.islink(dst):
                src = resolve_src(val)
                if os.path.isdir(src):
                    populate_dir_from_src(dst, src, set())
            continue
        if not val:
            open(dst, "ab").close()
        else:
            src = resolve_src(val)
            os.symlink(src, dst)
PYEOF
      return 0
    fi
  fi

  local line rest key val rem seg bad_key dst src part n
  local -a parts=()
  while IFS= read -r line || [[ -n "$line" ]]; do
    line="${line%$'\r'}"
    [[ -z "$line" ]] && continue
    if [[ "${line:0:1}" == " " ]]; then
      rest="${line# }"
      [[ "$rest" != *" "* ]] && continue
      key="$(unescape_manifest_field "${rest%% *}")"
      val="$(unescape_manifest_field "${rest#* }")"
    else
      [[ "$line" != *" "* ]] && continue
      key="${line%% *}"
      val="${line#* }"
    fi
    [[ -z "$key" || "$key" == /* ]] && continue
    rem="$key"
    bad_key=false
    parts=()
    while [[ -n "$rem" ]]; do
      if [[ "$rem" == */* ]]; then
        seg="${rem%%/*}"
        rem="${rem#*/}"
      else
        seg="$rem"
        rem=""
      fi
      if [[ -z "$seg" || "$seg" == "." ]]; then
        continue
      elif [[ "$seg" == ".." ]]; then
        bad_key=true
        break
      fi
      parts+=("$seg")
    done
    n=${#parts[@]}
    if [[ "$bad_key" == "true" ]] || (( n == 0 )); then
      continue
    fi
    if (( n > 1 )); then
      ensure_local_dir_bash "${parts[@]:0:n-1}" || continue
    fi
    dst="$MANIFEST_RUNFILES_ROOT"
    for part in "${parts[@]}"; do
      dst="$dst/$part"
    done
    if [[ -e "$dst" || -L "$dst" ]]; then
      if [[ -n "$val" && -d "$dst" && ! -L "$dst" ]]; then
        if [[ "$val" != /* ]]; then
          src="$CALLER_PWD/$val"
        else
          src="$val"
        fi
        if [[ -d "$src" ]]; then
          populate_dir_from_src_bash "$dst" "$src" 0
        fi
      fi
      continue
    fi
    if [[ -z "$val" ]]; then
      : > "$dst"
    else
      if [[ "$val" != /* ]]; then
        src="$CALLER_PWD/$val"
      else
        src="$val"
      fi
      ln -s "$src" "$dst"
    fi
  done < "$manifest"
}

CALLER_PWD="$(pwd -P)"
if [[ -n "${RUNFILES_MANIFEST_FILE:-}" && "$RUNFILES_MANIFEST_FILE" != /* ]]; then
  export RUNFILES_MANIFEST_FILE="$CALLER_PWD/$RUNFILES_MANIFEST_FILE"
fi
if [[ -n "${RUNFILES_DIR:-}" && "$RUNFILES_DIR" != /* ]]; then
  export RUNFILES_DIR="$CALLER_PWD/$RUNFILES_DIR"
fi
if [[ -n "${TEST_SRCDIR:-}" && "$TEST_SRCDIR" != /* ]]; then
  export TEST_SRCDIR="$CALLER_PWD/$TEST_SRCDIR"
fi

REWINDPY_BIN="$(resolve_runfile %%REWINDPY_RLOCATION%%)"
REWINDPY_INIT_RLOC=%%REWINDPY_INIT_RLOCATION%%
REWINDPY_INIT="$(resolve_runfile "$REWINDPY_INIT_RLOC")"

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
RUNFILES_ROOT=""
if [[ "${RUNFILES_MANIFEST_ONLY:-}" != "1" ]] && phys_root="$(find_physical_runfiles_root)"; then
  if [[ -d "$phys_root/$WORKSPACE_NAME" ]]; then
    RUNFILES_ROOT="$phys_root"
  elif manifest="$(find_runfiles_manifest)"; then
    materialize_manifest_runfiles "$manifest" "$PYTHON_BIN"
    RUNFILES_ROOT="$MANIFEST_RUNFILES_ROOT"
    export RUNFILES_DIR="$RUNFILES_ROOT"
    export TEST_SRCDIR="$RUNFILES_ROOT"
  else
    RUNFILES_ROOT="$phys_root"
  fi
elif manifest="$(find_runfiles_manifest)"; then
  materialize_manifest_runfiles "$manifest" "$PYTHON_BIN"
  RUNFILES_ROOT="$MANIFEST_RUNFILES_ROOT"
  export RUNFILES_DIR="$RUNFILES_ROOT"
  export TEST_SRCDIR="$RUNFILES_ROOT"
else
  echo "rewind: unable to locate runfiles root" >&2
  exit 1
fi

if [[ -e "$RUNFILES_ROOT/$REWINDPY_INIT_RLOC" ]]; then
  REWINDPY_SRC_DIR="$(cd "$(dirname "$(dirname "$RUNFILES_ROOT/$REWINDPY_INIT_RLOC")")" && pwd -P)"
else
  REWINDPY_SRC_DIR="$(cd "$(dirname "$(dirname "$REWINDPY_INIT")")" && pwd -P)"
fi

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
target_workspace_qualified=%%TARGET_WORKSPACE_QUALIFIED%%
target_pre_resolved=%%TARGET_PRE_RESOLVED%%
test_filter="${TESTBRIDGE_TEST_ONLY:-${TEST_BRIDGE_TEST_ONLY:-}}"
if [[ -n "$test_filter" && "$test_filter" == *"::"* ]]; then
  target="$test_filter"
  target_workspace_qualified="false"
  target_pre_resolved="false"
fi
if [[ "$target" == //* ]]; then
  target="${target#//}"
  target="${target#:}"
  target_workspace_qualified="true"
elif [[ "$target" == /* ]]; then
  target_workspace_qualified="true"
fi
target_file="${target%%::*}"
if [[ "$target" == *"::"* ]]; then
  target_suffix="::${target#*::}"
else
  target_suffix=""
fi
if [[ "$target_workspace_qualified" != "true" ]]; then
  while [[ "$target_file" == ./* ]]; do
    target_file="${target_file#./}"
  done
  if [[ "$target_pre_resolved" != "true" && -n "$pkg_prefix" && -e "$pkg_prefix/$target_file" ]]; then
    target="$pkg_prefix/$target_file$target_suffix"
  else
    target="$target_file$target_suffix"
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
  shard_status_file="$TEST_SHARD_STATUS_FILE"
  if [[ "$shard_status_file" != /* ]]; then
    shard_status_file="$CALLER_PWD/$shard_status_file"
  fi
  touch "$shard_status_file"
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
