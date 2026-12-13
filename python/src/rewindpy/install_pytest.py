"""Idempotent always-on pytest installer, uninstaller, and status inspector.

PYTEST_DONT_REWRITE
"""

from __future__ import annotations

from pathlib import Path
import re
import shlex
from typing import Any

try:
    import tomllib as _tomllib
except ImportError:  # Python < 3.11
    _tomllib = None  # type: ignore[assignment]

MARKER_START: str = "# >>> rewindpy always-on start >>>"
MARKER_END: str = "# <<< rewindpy always-on end <<<"

_ALWAYS_ON_FLAG: str = "--rewind-always-on"
_CAPSULE_DIR_FLAG_PREFIX: str = "--rewind-capsule-dir="
_CAPSULE_DIR_FLAG: str = "--rewind-capsule-dir"
_PLUGIN_MODULE: str = "rewindpy.pytest_plugin"

_TABLE_HEADER_RE = re.compile(r"^\s*(\[\[?)([^\[\]]+)(\]\]?)\s*(?:#.*)?$")
_ADDOPTS_KEY_RE = re.compile(r"^(\s*addopts\s*=\s*)(.*)$")
_ALWAYS_ON_KEY_RE = re.compile(r"^\s*always_on\s*=")


def _toml_basic_str(value: str) -> str:
    """Serialize a Python string as a valid TOML basic string literal."""
    out: list[str] = ['"']
    for ch in value:
        if ch == "\\":
            out.append("\\\\")
        elif ch == '"':
            out.append('\\"')
        elif ch == "\b":
            out.append("\\b")
        elif ch == "\f":
            out.append("\\f")
        elif ch == "\n":
            out.append("\\n")
        elif ch == "\r":
            out.append("\\r")
        elif ch == "\t":
            out.append("\\t")
        elif ord(ch) < 0x20 or ord(ch) == 0x7F:
            out.append(f"\\u{ord(ch):04x}")
        else:
            out.append(ch)
    out.append('"')
    return "".join(out)


def _has_marker_block(text: str) -> bool:
    start_idx = -1
    for idx, line in enumerate(text.splitlines()):
        stripped = line.strip()
        if stripped == MARKER_START and start_idx == -1:
            start_idx = idx
        elif stripped == MARKER_END and start_idx != -1:
            return True
    return False


def _strip_marker_blocks(text: str) -> tuple[str, bool]:
    """Remove all MARKER_START..MARKER_END blocks cleanly, preserving surrounding text."""
    if not text:
        return "", False

    lines = text.splitlines(keepends=True)
    kept: list[str] = []
    removed_any = False
    in_block = False

    for line in lines:
        stripped = line.strip()
        if not in_block:
            if stripped == MARKER_START:
                in_block = True
                removed_any = True
                continue
            kept.append(line)
        else:
            if stripped == MARKER_END:
                in_block = False
            continue

    if not removed_any:
        return text, False

    # Collapse trailing blank lines left behind by an EOF-appended marker block.
    while kept and kept[-1].strip() == "":
        kept.pop()

    if not kept:
        return "", True

    result = "".join(kept)
    if not result.endswith("\n"):
        result += "\n"
    return result, True


def _replace_or_append_marker_block(text: str, block: str) -> str:
    """Replace the first marker block in place or append a new block cleanly."""
    lines = text.splitlines(keepends=True)
    start_idx: int | None = None
    end_idx: int | None = None
    for idx, line in enumerate(lines):
        stripped = line.strip()
        if stripped == MARKER_START and start_idx is None:
            start_idx = idx
        elif stripped == MARKER_END and start_idx is not None:
            end_idx = idx
            break

    block_with_nl = block if block.endswith("\n") else f"{block}\n"
    if start_idx is not None and end_idx is not None:
        updated_lines = lines[:start_idx] + [block_with_nl] + lines[end_idx + 1 :]
        return "".join(updated_lines)

    if not text.strip():
        return block_with_nl

    base = text.rstrip("\r\n")
    return f"{base}\n\n{block_with_nl}"


def _build_conftest_block(capsule_dir: str | None) -> str:
    lines = [
        MARKER_START,
        "import os",
        "import sys as _rewind_sys",
        "",
        'os.environ.setdefault("REWIND_ALWAYS_ON", "1")',
    ]
    if capsule_dir is not None:
        lines.append(f'os.environ.setdefault("REWIND_CAPSULE_DIR", {capsule_dir!r})')
    lines.extend(
        [
            f"if {_PLUGIN_MODULE!r} not in _rewind_sys.modules:",
            '    if "pytest_plugins" not in globals():',
            f"        pytest_plugins = [{_PLUGIN_MODULE!r}]",
            "    elif isinstance(pytest_plugins, str):",
            f"        if pytest_plugins != {_PLUGIN_MODULE!r}:",
            f"            pytest_plugins = [pytest_plugins, {_PLUGIN_MODULE!r}]",
            "    else:",
            "        _rewind_plugins = list(pytest_plugins)",
            f"        if {_PLUGIN_MODULE!r} not in _rewind_plugins:",
            f"            _rewind_plugins.append({_PLUGIN_MODULE!r})",
            "        pytest_plugins = _rewind_plugins",
            "        del _rewind_plugins",
            "del _rewind_sys",
            MARKER_END,
        ]
    )
    return "\n".join(lines)


def _normalize_toml_table_name(raw_name: str) -> str:
    parts = [part.strip() for part in raw_name.split(".")]
    cleaned: list[str] = []
    for part in parts:
        if len(part) >= 2 and (
            (part[0] == '"' and part[-1] == '"') or (part[0] == "'" and part[-1] == "'")
        ):
            cleaned.append(part[1:-1])
        else:
            cleaned.append(part)
    return ".".join(cleaned)


def _update_multiline_delim(line: str, active_delim: str | None) -> str | None:
    """Track whether a TOML multi-line string delimiter (''' or \"\"\") remains open."""
    i = 0
    n = len(line)
    in_single = False
    in_double = False

    while i < n:
        if active_delim is not None:
            if line.startswith(active_delim, i):
                active_delim = None
                i += 3
                continue
            if active_delim == '"""' and line[i] == "\\":
                i += 2
                continue
            i += 1
            continue

        ch = line[i]
        if in_double:
            if ch == "\\":
                i += 2
                continue
            if ch == '"':
                in_double = False
            i += 1
            continue
        if in_single:
            if ch == "'":
                in_single = False
            i += 1
            continue

        if ch == "#":
            break
        if line.startswith('"""', i):
            active_delim = '"""'
            i += 3
            continue
        if line.startswith("'''", i):
            active_delim = "'''"
            i += 3
            continue
        if ch == '"':
            in_double = True
        elif ch == "'":
            in_single = True
        i += 1

    return active_delim


def _find_toml_section(lines: list[str], target_table: str) -> tuple[int, int] | None:
    """Return (header_line_idx, end_line_idx) for a TOML [table] section, or None."""
    active_delim: str | None = None
    header_idx: int | None = None

    for idx, line in enumerate(lines):
        if active_delim is not None:
            active_delim = _update_multiline_delim(line, active_delim)
            continue

        match = _TABLE_HEADER_RE.match(line)
        if match and match.group(1) == "[" and match.group(3) == "]":
            table_name = _normalize_toml_table_name(match.group(2))
            if header_idx is not None:
                return header_idx, idx
            if table_name == target_table:
                header_idx = idx
        elif match and header_idx is not None:
            return header_idx, idx

        active_delim = _update_multiline_delim(line, active_delim)

    if header_idx is not None:
        return header_idx, len(lines)
    return None


def _find_addopts_line(lines: list[str], start: int, end: int) -> int | None:
    active_delim: str | None = None
    for idx in range(start, end):
        line = lines[idx]
        if active_delim is not None:
            active_delim = _update_multiline_delim(line, active_delim)
            continue
        stripped = line.lstrip()
        if stripped and not stripped.startswith("#") and _ADDOPTS_KEY_RE.match(line):
            return idx
        active_delim = _update_multiline_delim(line, active_delim)
    return None


def _parse_toml_string_literal(raw: str, pos: int) -> tuple[str, int]:
    """Parse a TOML string literal starting at `pos`; return (value, end_pos)."""
    if raw.startswith('"""', pos):
        pos += 3
        if pos < len(raw) and raw[pos] == "\n":
            pos += 1
        elif raw.startswith("\r\n", pos):
            pos += 2
        chars: list[str] = []
        while pos < len(raw):
            if raw.startswith('"""', pos):
                return "".join(chars), pos + 3
            ch = raw[pos]
            if ch == "\\":
                pos += 1
                if pos >= len(raw):
                    break
                esc = raw[pos]
                if esc in ("\n", "\r"):
                    while pos < len(raw) and raw[pos] in (" ", "\t", "\r", "\n"):
                        pos += 1
                    continue
                chars.append(_decode_toml_escape(esc, raw, pos))
                pos += _escape_advance(esc)
                continue
            chars.append(ch)
            pos += 1
        raise ValueError("unterminated TOML multi-line basic string")

    if raw.startswith("'''", pos):
        pos += 3
        if pos < len(raw) and raw[pos] == "\n":
            pos += 1
        elif raw.startswith("\r\n", pos):
            pos += 2
        end = raw.find("'''", pos)
        if end == -1:
            raise ValueError("unterminated TOML multi-line literal string")
        return raw[pos:end], end + 3

    quote = raw[pos]
    pos += 1
    if quote == "'":
        end = raw.find("'", pos)
        if end == -1:
            raise ValueError("unterminated TOML literal string")
        return raw[pos:end], end + 1

    if quote == '"':
        chars = []
        while pos < len(raw):
            ch = raw[pos]
            if ch == '"':
                return "".join(chars), pos + 1
            if ch == "\\":
                pos += 1
                if pos >= len(raw):
                    break
                esc = raw[pos]
                chars.append(_decode_toml_escape(esc, raw, pos))
                pos += _escape_advance(esc)
                continue
            chars.append(ch)
            pos += 1
        raise ValueError("unterminated TOML basic string")

    raise ValueError(f"expected TOML string at index {pos}")


def _decode_toml_escape(esc: str, raw: str, pos: int) -> str:
    simple = {
        "b": "\b",
        "t": "\t",
        "n": "\n",
        "f": "\f",
        "r": "\r",
        '"': '"',
        "\\": "\\",
    }
    if esc in simple:
        return simple[esc]
    if esc == "u" and pos + 4 < len(raw):
        return chr(int(raw[pos + 1 : pos + 5], 16))
    if esc == "U" and pos + 8 < len(raw):
        return chr(int(raw[pos + 1 : pos + 9], 16))
    return esc


def _escape_advance(esc: str) -> int:
    if esc == "u":
        return 5
    if esc == "U":
        return 9
    return 1


def _find_array_end(block: str, open_idx: int) -> int:
    """Locate matching `]` for a TOML array starting at `open_idx`."""
    pos = open_idx
    depth = 0
    n = len(block)
    while pos < n:
        ch = block[pos]
        if ch == "#":
            nl = block.find("\n", pos)
            if nl == -1:
                break
            pos = nl + 1
            continue
        if ch in ('"', "'"):
            _, pos = _parse_toml_string_literal(block, pos)
            continue
        if ch == "[":
            depth += 1
        elif ch == "]":
            depth -= 1
            if depth == 0:
                return pos
        pos += 1
    raise ValueError("unterminated TOML array in addopts")


def _parse_toml_array_strings(array_text: str) -> list[str]:
    items: list[str] = []
    pos = 1  # skip '['
    n = len(array_text) - 1  # before ']'
    while pos < n:
        ch = array_text[pos]
        if ch in (" ", "\t", "\r", "\n", ","):
            pos += 1
            continue
        if ch == "#":
            nl = array_text.find("\n", pos)
            if nl == -1:
                break
            pos = nl + 1
            continue
        if ch in ('"', "'"):
            val, pos = _parse_toml_string_literal(array_text, pos)
            items.append(val)
            continue
        raise ValueError(f"unsupported non-string element in addopts array at index {pos}")
    return items


def _strip_rewind_flags(tokens: list[str]) -> list[str]:
    cleaned: list[str] = []
    skip_next = False
    for tok in tokens:
        if skip_next:
            skip_next = False
            continue
        if tok == _ALWAYS_ON_FLAG:
            continue
        if tok.startswith(_CAPSULE_DIR_FLAG_PREFIX):
            continue
        if tok == _CAPSULE_DIR_FLAG:
            skip_next = True
            continue
        cleaned.append(tok)
    return cleaned


def _apply_rewind_flags(tokens: list[str], capsule_dir: str | None) -> list[str]:
    base = _strip_rewind_flags(tokens)
    base.append(_ALWAYS_ON_FLAG)
    if capsule_dir is not None:
        base.append(f"{_CAPSULE_DIR_FLAG_PREFIX}{capsule_dir}")
    return base


def _rewrite_addopts_in_lines(
    lines: list[str],
    addopts_idx: int,
    *,
    install: bool,
    capsule_dir: str | None = None,
) -> list[str]:
    first_line = lines[addopts_idx]
    match = _ADDOPTS_KEY_RE.match(first_line)
    if match is None:
        return lines
    prefix, rhs = match.group(1), match.group(2)
    rhs_stripped = rhs.lstrip()
    leading_ws = first_line[: len(first_line) - len(first_line.lstrip())]

    if rhs_stripped.startswith("["):
        joined_tail = "".join(lines[addopts_idx:])
        open_idx = joined_tail.index("[", len(prefix))
        close_idx = _find_array_end(joined_tail, open_idx)
        array_text = joined_tail[open_idx : close_idx + 1]
        after_close = joined_tail[close_idx + 1 :]
        nl_pos = after_close.find("\n")
        if nl_pos == -1:
            trailing_comment = after_close
            consumed_len = len(joined_tail)
        else:
            trailing_comment = after_close[: nl_pos + 1]
            consumed_len = close_idx + 1 + nl_pos + 1

        # Count how many lines in `lines[addopts_idx:]` were consumed.
        consumed_text = joined_tail[:consumed_len]
        consumed_line_count = len(consumed_text.splitlines(keepends=True))
        is_multiline = "\n" in array_text

        items = _parse_toml_array_strings(array_text)
        new_items = (
            _apply_rewind_flags(items, capsule_dir)
            if install
            else _strip_rewind_flags(items)
        )

        if is_multiline:
            inner_indent = f"{leading_ws}    "
            if new_items:
                body = "\n".join(f"{inner_indent}{_toml_basic_str(x)}," for x in new_items)
                new_array = f"[\n{body}\n{leading_ws}]"
            else:
                new_array = "[]"
        else:
            new_array = "[" + ", ".join(_toml_basic_str(x) for x in new_items) + "]"

        if not trailing_comment.endswith("\n"):
            trailing_comment += "\n"
        replacement_lines = (f"{prefix}{new_array}{trailing_comment}").splitlines(keepends=True)
        return (
            lines[:addopts_idx]
            + replacement_lines
            + lines[addopts_idx + consumed_line_count :]
        )

    if rhs_stripped.startswith(('"', "'")):
        joined_tail = "".join(lines[addopts_idx:])
        str_start = len(prefix) + (len(rhs) - len(rhs_stripped))
        str_val, str_end = _parse_toml_string_literal(joined_tail, str_start)
        after_str = joined_tail[str_end:]
        nl_pos = after_str.find("\n")
        if nl_pos == -1:
            trailing_comment = after_str
            consumed_len = len(joined_tail)
        else:
            trailing_comment = after_str[: nl_pos + 1]
            consumed_len = str_end + nl_pos + 1

        consumed_line_count = len(joined_tail[:consumed_len].splitlines(keepends=True))
        tokens = shlex.split(str_val)
        new_tokens = (
            _apply_rewind_flags(tokens, capsule_dir)
            if install
            else _strip_rewind_flags(tokens)
        )
        new_str = _toml_basic_str(shlex.join(new_tokens))
        if not trailing_comment.endswith("\n"):
            trailing_comment += "\n"
        replacement_lines = (f"{prefix}{new_str}{trailing_comment}").splitlines(keepends=True)
        return (
            lines[:addopts_idx]
            + replacement_lines
            + lines[addopts_idx + consumed_line_count :]
        )

    return lines


def _extract_addopts_tokens(text: str) -> list[str]:
    lines = text.splitlines(keepends=True)
    section = _find_toml_section(lines, "tool.pytest.ini_options")
    if section is None:
        return []
    addopts_idx = _find_addopts_line(lines, section[0] + 1, section[1])
    if addopts_idx is None:
        return []
    line = lines[addopts_idx]
    match = _ADDOPTS_KEY_RE.match(line)
    if match is None:
        return []
    prefix, rhs = match.group(1), match.group(2)
    rhs_stripped = rhs.lstrip()
    joined_tail = "".join(lines[addopts_idx:])
    if rhs_stripped.startswith("["):
        open_idx = joined_tail.index("[", len(prefix))
        close_idx = _find_array_end(joined_tail, open_idx)
        return _parse_toml_array_strings(joined_tail[open_idx : close_idx + 1])
    if rhs_stripped.startswith(('"', "'")):
        str_start = len(prefix) + (len(rhs) - len(rhs_stripped))
        val, _ = _parse_toml_string_literal(joined_tail, str_start)
        return shlex.split(val)
    return []


def _validate_toml_if_supported(text: str) -> None:
    if _tomllib is not None and text.strip():
        _tomllib.loads(text)


def _install_pyproject(pyproject_path: Path, capsule_dir: str | None) -> bool:
    original_exists = pyproject_path.is_file()
    original_text = pyproject_path.read_text(encoding="utf-8") if original_exists else ""

    # Strip existing marker blocks first so repeated calls with or without capsule_dir
    # are 100% idempotent.
    base_text, _ = _strip_marker_blocks(original_text)
    lines = base_text.splitlines(keepends=True)

    flags = _apply_rewind_flags([], capsule_dir)
    addopts_toml = "[" + ", ".join(_toml_basic_str(item) for item in flags) + "]"

    ini_section = _find_toml_section(lines, "tool.pytest.ini_options")
    rewindpy_section = _find_toml_section(lines, "tool.rewindpy")

    if ini_section is None:
        block_lines = [
            MARKER_START,
            "[tool.pytest.ini_options]",
            f"addopts = {addopts_toml}",
        ]
        if rewindpy_section is None:
            block_lines.extend(
                [
                    "",
                    "[tool.rewindpy]",
                    "always_on = true",
                ]
            )
        block_lines.append(MARKER_END)
        new_text = _replace_or_append_marker_block(base_text, "\n".join(block_lines))
        lines = new_text.splitlines(keepends=True)
    else:
        addopts_idx = _find_addopts_line(lines, ini_section[0] + 1, ini_section[1])
        if addopts_idx is not None:
            lines = _rewrite_addopts_in_lines(
                lines, addopts_idx, install=True, capsule_dir=capsule_dir
            )
        else:
            insert_at = ini_section[0] + 1
            marker_lines = [
                f"{MARKER_START}\n",
                f"addopts = {addopts_toml}\n",
                f"{MARKER_END}\n",
            ]
            lines = lines[:insert_at] + marker_lines + lines[insert_at:]

        rewindpy_section = _find_toml_section(lines, "tool.rewindpy")
        if rewindpy_section is None:
            base_after_ini = "".join(lines)
            rewindpy_block = "\n".join(
                [
                    MARKER_START,
                    "[tool.rewindpy]",
                    "always_on = true",
                    MARKER_END,
                ]
            )
            new_text = _replace_or_append_marker_block(base_after_ini, rewindpy_block)
            lines = new_text.splitlines(keepends=True)
        else:
            has_always_on = any(
                _ALWAYS_ON_KEY_RE.match(lines[i])
                for i in range(rewindpy_section[0] + 1, rewindpy_section[1])
            )
            if not has_always_on:
                insert_at = rewindpy_section[0] + 1
                marker_lines = [
                    f"{MARKER_START}\n",
                    "always_on = true\n",
                    f"{MARKER_END}\n",
                ]
                lines = lines[:insert_at] + marker_lines + lines[insert_at:]

    final_text = "".join(lines)
    if final_text and not final_text.endswith("\n"):
        final_text += "\n"
    _validate_toml_if_supported(final_text)

    if original_exists and final_text == original_text:
        return False
    pyproject_path.parent.mkdir(parents=True, exist_ok=True)
    pyproject_path.write_text(final_text, encoding="utf-8")
    return True


def _uninstall_pyproject(pyproject_path: Path) -> bool:
    if not pyproject_path.is_file():
        return False
    original_text = pyproject_path.read_text(encoding="utf-8")
    stripped_text, _ = _strip_marker_blocks(original_text)
    lines = stripped_text.splitlines(keepends=True)

    ini_section = _find_toml_section(lines, "tool.pytest.ini_options")
    if ini_section is not None:
        addopts_idx = _find_addopts_line(lines, ini_section[0] + 1, ini_section[1])
        if addopts_idx is not None:
            lines = _rewrite_addopts_in_lines(lines, addopts_idx, install=False)

    final_text = "".join(lines)
    if final_text == original_text:
        return False
    _validate_toml_if_supported(final_text)
    pyproject_path.write_text(final_text, encoding="utf-8")
    return True


def pytest_always_on_status(project_root: str | Path) -> dict[str, Any]:
    """Inspect whether rewindpy always-on pytest integration is installed."""
    root = Path(project_root)
    conftest_path = root / "conftest.py"
    pyproject_path = root / "pyproject.toml"

    conftest_installed = False
    if conftest_path.is_file():
        conftest_text = conftest_path.read_text(encoding="utf-8")
        conftest_installed = _has_marker_block(conftest_text)

    pyproject_installed = False
    if pyproject_path.is_file():
        pyproject_text = pyproject_path.read_text(encoding="utf-8")
        if _has_marker_block(pyproject_text):
            pyproject_installed = True
        else:
            try:
                tokens = _extract_addopts_tokens(pyproject_text)
                pyproject_installed = _ALWAYS_ON_FLAG in tokens
            except ValueError:
                pyproject_installed = False

    if conftest_installed and pyproject_installed:
        mode = "both"
    elif conftest_installed:
        mode = "conftest"
    elif pyproject_installed:
        mode = "pyproject"
    else:
        mode = "none"

    return {
        "installed": conftest_installed or pyproject_installed,
        "mode": mode,
        "conftest_installed": conftest_installed,
        "pyproject_installed": pyproject_installed,
        "conftest_path": str(conftest_path),
        "pyproject_path": str(pyproject_path),
    }


def install_pytest_always_on(
    project_root: str | Path,
    mode: str = "conftest",
    *,
    capsule_dir: str | None = None,
) -> dict[str, Any]:
    """Idempotently install rewindpy always-on pytest configuration."""
    if mode not in ("conftest", "pyproject"):
        raise ValueError(f"invalid mode {mode!r}; expected 'conftest' or 'pyproject'")

    root = Path(project_root)
    if mode == "conftest":
        conftest_path = root / "conftest.py"
        original_exists = conftest_path.is_file()
        original_text = (
            conftest_path.read_text(encoding="utf-8") if original_exists else ""
        )
        block = _build_conftest_block(capsule_dir)
        new_text = _replace_or_append_marker_block(original_text, block)
        changed = (not original_exists) or (new_text != original_text)
        if changed:
            conftest_path.parent.mkdir(parents=True, exist_ok=True)
            conftest_path.write_text(new_text, encoding="utf-8")
        status = pytest_always_on_status(root)
        status["changed"] = changed
        status["target_path"] = str(conftest_path)
        return status

    pyproject_path = root / "pyproject.toml"
    changed = _install_pyproject(pyproject_path, capsule_dir)
    status = pytest_always_on_status(root)
    status["changed"] = changed
    status["target_path"] = str(pyproject_path)
    return status


def uninstall_pytest_always_on(project_root: str | Path) -> dict[str, Any]:
    """Idempotently remove rewindpy always-on pytest configuration."""
    root = Path(project_root)
    conftest_path = root / "conftest.py"
    pyproject_path = root / "pyproject.toml"

    modified_files: list[str] = []
    removed_files: list[str] = []

    if conftest_path.is_file():
        original_conftest = conftest_path.read_text(encoding="utf-8")
        stripped_conftest, had_markers = _strip_marker_blocks(original_conftest)
        if had_markers:
            if not stripped_conftest.strip():
                conftest_path.unlink()
                removed_files.append(str(conftest_path))
            elif stripped_conftest != original_conftest:
                conftest_path.write_text(stripped_conftest, encoding="utf-8")
                modified_files.append(str(conftest_path))

    if _uninstall_pyproject(pyproject_path):
        modified_files.append(str(pyproject_path))

    status = pytest_always_on_status(root)
    status["changed"] = bool(modified_files or removed_files)
    status["modified_files"] = modified_files
    status["removed_files"] = removed_files
    return status


__all__ = [
    "MARKER_END",
    "MARKER_START",
    "install_pytest_always_on",
    "pytest_always_on_status",
    "uninstall_pytest_always_on",
]
