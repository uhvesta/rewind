#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd -P)"
TPL="$SCRIPT_DIR/py_runner.sh.tpl"
if [[ ! -f "$TPL" ]]; then
  echo "Missing template: $TPL" >&2
  exit 1
fi

WORK_TMP="$(mktemp -d "${TEST_TMPDIR:-${TMPDIR:-/tmp}}/rewind-py-manifest-test.XXXXXX")"
HELPER_LIB="$WORK_TMP/manifest_helpers.sh"
sed '/^CALLER_PWD=/,$d' "$TPL" > "$HELPER_LIB"
# shellcheck source=/dev/null
source "$HELPER_LIB"

test_cleanup() {
  cleanup
  rm -rf "$WORK_TMP"
}
trap test_cleanup EXIT

run_case() {
  local mode_name="$1"
  local py_helper="$2"
  local case_dir="$WORK_TMP/$mode_name"
  local ext_dir="$case_dir/external_pkg"
  local other_file="$case_dir/override_src.py"
  local manifest="$case_dir/MANIFEST"

  mkdir -p "$ext_dir/nested" "$case_dir/caller"
  printf 'original_content\n' > "$ext_dir/existing.py"
  printf 'orig_nested\n' > "$ext_dir/nested/orig.py"
  printf 'secret\n' > "$ext_dir/.hidden_cfg"
  printf 'override_content\n' > "$other_file"
  printf 'not_a_dir\n' > "$case_dir/plain_file.txt"

  cat > "$manifest" <<EOF
ws/pkg $ext_dir
ws/pkg/__init__.py 
ws/pkg/empty_dir_child/sub/__init__.py 
ws/pkg/nested/added.py 
ws/pkg/override.py $other_file
ws/pkg/existing.py 
ws/pkg_rev/a.py $other_file
ws/pkg_rev $ext_dir
ws/file_parent $case_dir/plain_file.txt
ws/file_parent/child.py 
EOF

  CALLER_PWD="$case_dir/caller"
  MANIFEST_RUNFILES_ROOT=""
  materialize_manifest_runfiles "$manifest" "$py_helper"
  local root="$MANIFEST_RUNFILES_ROOT"

  # 1. External directory must NOT be mutated by child empty-file or symlink entries.
  if [[ -e "$ext_dir/__init__.py" ]]; then
    echo "FAIL [$mode_name]: __init__.py leaked into external symlink target $ext_dir" >&2
    exit 1
  fi
  if [[ -e "$ext_dir/empty_dir_child" ]]; then
    echo "FAIL [$mode_name]: empty_dir_child leaked into external symlink target $ext_dir" >&2
    exit 1
  fi
  if [[ -e "$ext_dir/nested/added.py" ]]; then
    echo "FAIL [$mode_name]: nested/added.py leaked into external symlink target $ext_dir" >&2
    exit 1
  fi
  if [[ -e "$ext_dir/override.py" ]]; then
    echo "FAIL [$mode_name]: override.py leaked into external symlink target $ext_dir" >&2
    exit 1
  fi
  if [[ "$(cat "$ext_dir/existing.py")" != "original_content" ]]; then
    echo "FAIL [$mode_name]: existing.py in external dir was modified" >&2
    exit 1
  fi

  # 2. Materialized runfiles tree must contain local dirs and all expected entries.
  if [[ -L "$root/ws/pkg" || ! -d "$root/ws/pkg" ]]; then
    echo "FAIL [$mode_name]: ws/pkg should be materialized as a real dir" >&2
    exit 1
  fi
  if [[ ! -f "$root/ws/pkg/__init__.py" || -L "$root/ws/pkg/__init__.py" ]]; then
    echo "FAIL [$mode_name]: ws/pkg/__init__.py missing or wrong type" >&2
    exit 1
  fi
  if [[ ! -f "$root/ws/pkg/empty_dir_child/sub/__init__.py" ]]; then
    echo "FAIL [$mode_name]: ws/pkg/empty_dir_child/sub/__init__.py missing" >&2
    exit 1
  fi
  if [[ ! -f "$root/ws/pkg/nested/added.py" || "$(cat "$root/ws/pkg/nested/orig.py")" != "orig_nested" ]]; then
    echo "FAIL [$mode_name]: ws/pkg/nested entries missing" >&2
    exit 1
  fi
  if [[ "$(cat "$root/ws/pkg/.hidden_cfg")" != "secret" ]]; then
    echo "FAIL [$mode_name]: dotfile .hidden_cfg lost during directory materialization" >&2
    exit 1
  fi
  if [[ "$(cat "$root/ws/pkg/override.py")" != "override_content" ]]; then
    echo "FAIL [$mode_name]: override.py missing or wrong content" >&2
    exit 1
  fi
  if [[ "$(cat "$root/ws/pkg/existing.py")" != "original_content" ]]; then
    echo "FAIL [$mode_name]: existing.py content mismatch" >&2
    exit 1
  fi

  # 3. Reverse ordering (child before directory entry) should also expose directory entries.
  if [[ "$(cat "$root/ws/pkg_rev/a.py")" != "override_content" ]]; then
    echo "FAIL [$mode_name]: ws/pkg_rev/a.py missing" >&2
    exit 1
  fi
  if [[ "$(cat "$root/ws/pkg_rev/existing.py")" != "original_content" ]]; then
    echo "FAIL [$mode_name]: ws/pkg_rev/existing.py missing" >&2
    exit 1
  fi

  # 4. Symlinked regular file ancestor must not crash or write child through file.
  if [[ -e "$root/ws/file_parent/child.py" ]]; then
    echo "FAIL [$mode_name]: child under symlinked regular file should not exist" >&2
    exit 1
  fi

  cleanup
  MANIFEST_RUNFILES_ROOT=""
}

if command -v python3 >/dev/null 2>&1; then
  run_case "python" "$(command -v python3)"
fi
run_case "bash_fallback" ""

echo "PASS: test_py_runner_manifest"
