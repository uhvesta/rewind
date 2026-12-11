"""PEP 669 sys.monitoring and sys.settrace preemption and unmanaged-thread detection."""

from __future__ import annotations

import collections
import dis
import inspect
import os
import sys
import sysconfig
import threading
import types
from pathlib import Path
from typing import Any

from . import _orig
from .protocol import normalize_loc, normalize_preempt_on
from .scheduler import _INTERNAL_OS_IDENTS, RewindAbortError, RewindScheduler

_MONITORING_DISABLE = getattr(getattr(sys, "monitoring", None), "DISABLE", None)
_orig_get_ident = _orig.orig_get_ident

_REWINDPY_DIR = os.path.abspath(os.path.dirname(__file__))
_STDLIB_DIRS = tuple(
    os.path.abspath(p)
    for p in (
        sysconfig.get_path("stdlib"),
        sysconfig.get_path("platstdlib"),
    )
    if p
)

_UNKNOWN_EXPR = ("unknown",)
_MISSING = object()
_KEYED_READ_METHODS = frozenset({"get"})
_KEYED_WRITE_METHODS = frozenset({"pop", "setdefault"})
_KEYED_CONTAINER_METHODS = _KEYED_READ_METHODS | _KEYED_WRITE_METHODS
_CONTAINER_WRITE_METHODS = frozenset(
    {
        "append",
        "appendleft",
        "extend",
        "extendleft",
        "insert",
        "pop",
        "popitem",
        "remove",
        "discard",
        "clear",
        "sort",
        "reverse",
        "update",
        "setdefault",
        "add",
        "rotate",
        "intersection_update",
        "difference_update",
        "symmetric_difference_update",
    }
)
_CONTAINER_READ_METHODS = frozenset(
    {"get", "keys", "values", "items", "copy", "count", "index"}
)
_SHARED_PREEMPT_OPNAMES = frozenset(
    {
        "LOAD_ATTR",
        "LOAD_METHOD",
        "STORE_ATTR",
        "DELETE_ATTR",
        "LOAD_GLOBAL",
        "STORE_GLOBAL",
        "DELETE_GLOBAL",
        "BINARY_SUBSCR",
        "STORE_SUBSCR",
        "DELETE_SUBSCR",
        "LOAD_SUPER_ATTR",
        "LOAD_ZERO_SUPER_ATTR",
        "LOAD_FROM_DICT_OR_GLOBALS",
        "STORE_DEREF",
        "DELETE_DEREF",
        "BINARY_SLICE",
        "STORE_SLICE",
        "CALL",
        "CALL_KW",
        "CALL_FUNCTION_EX",
        "CALL_METHOD",
        "CALL_FUNCTION",
        "CALL_FUNCTION_KW",
    }
)
_DEREF_LOAD_OPNAMES = frozenset(
    {
        "LOAD_DEREF",
        "LOAD_CLASSDEREF",
        "LOAD_FROM_DICT_OR_DEREF",
    }
)
_PURE_LOCAL_OPNAMES = frozenset(
    {
        "LOAD_FAST",
        "LOAD_FAST_BORROW",
        "LOAD_FAST_CHECK",
        "LOAD_FAST_AND_CLEAR",
        "LOAD_FAST_LOAD_FAST",
        "LOAD_FAST_BORROW_LOAD_FAST_BORROW",
        "STORE_FAST",
        "STORE_FAST_LOAD_FAST",
        "STORE_FAST_STORE_FAST",
        "DELETE_FAST",
        "LOAD_CONST",
        "LOAD_SMALL_INT",
        "NOP",
        "RESUME",
        "POP_TOP",
        "COPY",
        "DUP_TOP",
        "SWAP",
        "ROT_TWO",
        "UNARY_POSITIVE",
        "UNARY_NEGATIVE",
        "UNARY_NOT",
        "UNARY_INVERT",
        "BINARY_ADD",
        "BINARY_SUBTRACT",
        "BINARY_MULTIPLY",
        "BINARY_TRUE_DIVIDE",
        "BINARY_FLOOR_DIVIDE",
        "BINARY_MODULO",
        "COMPARE_OP",
        "IS_OP",
        "BUILD_TUPLE",
        "BUILD_LIST",
        "BUILD_SET",
        "BUILD_MAP",
        "BUILD_CONST_KEY_MAP",
        "BUILD_STRING",
        "BUILD_SLICE",
        "UNPACK_SEQUENCE",
    }
)
_IGNORED_OBJ_MOD_PREFIXES = (
    "rewindpy",
    "asyncio",
    "_asyncio",
    "threading",
    "queue",
    "concurrent",
    "_pytest",
    "pytest",
    "pluggy",
    "unittest",
)
_IGNORED_OBJ_TYPES = (
    types.ModuleType,
    type,
    types.FunctionType,
    types.BuiltinFunctionType,
    types.MethodType,
    types.CodeType,
    types.FrameType,
    types.TracebackType,
)
_PRIMITIVE_TYPES = (int, float, str, bytes, bytearray, bool, complex, range, slice, type(None))
_CONTAINER_TYPES = (dict, list, set, collections.deque)
_ATTR_SKIP_STATIC_TYPES = (
    types.FunctionType,
    types.BuiltinFunctionType,
    classmethod,
    staticmethod,
    property,
    types.WrapperDescriptorType,
    types.MethodDescriptorType,
    types.ClassMethodDescriptorType,
)
_HAS_JUMP = set(dis.hasjrel) | set(dis.hasjabs)
_UNCONDITIONAL_TERM_OPS = frozenset(
    {
        "RETURN_VALUE",
        "RETURN_CONST",
        "RAISE_VARARGS",
        "RERAISE",
        "JUMP_FORWARD",
        "JUMP_BACKWARD",
        "JUMP_BACKWARD_NO_INTERRUPT",
        "JUMP_ABSOLUTE",
        "JUMP_NO_INTERRUPT",
    }
)
_STACK_CONSUME_AND_PUSH_UNKNOWN = frozenset(
    {
        "BINARY_OP",
        "BINARY_ADD",
        "BINARY_SUBTRACT",
        "BINARY_MULTIPLY",
        "BINARY_TRUE_DIVIDE",
        "BINARY_FLOOR_DIVIDE",
        "BINARY_MODULO",
        "BINARY_POWER",
        "BINARY_LSHIFT",
        "BINARY_RSHIFT",
        "BINARY_AND",
        "BINARY_XOR",
        "BINARY_OR",
        "BINARY_MATRIX_MULTIPLY",
        "COMPARE_OP",
        "IS_OP",
        "CONTAINS_OP",
        "CALL",
        "CALL_KW",
        "CALL_FUNCTION_EX",
        "CALL_METHOD",
        "CALL_FUNCTION",
        "CALL_FUNCTION_KW",
        "BUILD_TUPLE",
        "BUILD_LIST",
        "BUILD_SET",
        "BUILD_MAP",
        "BUILD_CONST_KEY_MAP",
        "BUILD_STRING",
        "BUILD_SLICE",
        "UNARY_POSITIVE",
        "UNARY_NEGATIVE",
        "UNARY_NOT",
        "UNARY_INVERT",
        "GET_ITER",
        "GET_AITER",
        "GET_ANEXT",
        "TO_BOOL",
        "GET_LEN",
        "CHECK_EXC_MATCH",
        "FORMAT_VALUE",
        "CONVERT_VALUE",
        "LOAD_BUILD_CLASS",
        "MAKE_FUNCTION",
        "IMPORT_NAME",
        "IMPORT_FROM",
    }
)


def _safe_stack_effect(opcode: int, arg: int | None, *, jump: bool | None = None) -> int:
    try:
        if jump is None:
            return dis.stack_effect(opcode, arg)
        return dis.stack_effect(opcode, arg, jump=jump)
    except ValueError:
        return 0


def _is_ignored_mod(mod_name: str) -> bool:
    if not mod_name:
        return False
    return any(mod_name == p or mod_name.startswith(p + ".") for p in _IGNORED_OBJ_MOD_PREFIXES)


def _is_race_key_primitive(val: Any) -> bool:
    if isinstance(val, (str, int, bytes, bool)):
        return True
    if isinstance(val, tuple) and len(val) <= 8:
        return all(_is_race_key_primitive(item) for item in val)
    return False


def _eval_mem_expr(expr: Any, frame: Any) -> Any:
    if expr is None or not isinstance(expr, tuple):
        return _MISSING
    tag = expr[0]
    if tag == "unknown":
        return _MISSING
    if tag == "const":
        return expr[1]
    if tag == "local":
        name = expr[1]
        f_locals = frame.f_locals
        if name in f_locals:
            return f_locals[name]
        return _MISSING
    if tag == "global":
        name = expr[1]
        f_globals = frame.f_globals
        if name in f_globals:
            return f_globals[name]
        return _MISSING
    if tag == "attr":
        base_val = _eval_mem_expr(expr[1], frame)
        if base_val is _MISSING or base_val is None:
            return _MISSING
        attr_name = expr[2]
        try:
            inst_dict = object.__getattribute__(base_val, "__dict__")
            if isinstance(inst_dict, dict) and attr_name in inst_dict:
                return dict.__getitem__(inst_dict, attr_name)
        except Exception:
            pass
        try:
            static_val = inspect.getattr_static(base_val, attr_name, _MISSING)
        except Exception:
            return _MISSING
        if static_val is _MISSING:
            return _MISSING
        if isinstance(static_val, types.MemberDescriptorType):
            try:
                return static_val.__get__(base_val, type(base_val))
            except Exception:
                return _MISSING
        if hasattr(type(static_val), "__get__"):
            return _MISSING
        return static_val
    if tag == "subscr":
        base_val = _eval_mem_expr(expr[1], frame)
        key_val = _eval_mem_expr(expr[2], frame)
        if base_val is _MISSING or key_val is _MISSING:
            return _MISSING
        if isinstance(base_val, dict):
            try:
                return dict.__getitem__(base_val, key_val)
            except Exception:
                return _MISSING
        if isinstance(base_val, list) and isinstance(key_val, int) and not isinstance(key_val, bool):
            try:
                return list.__getitem__(base_val, key_val)
            except IndexError:
                return _MISSING
        if isinstance(base_val, tuple) and isinstance(key_val, int) and not isinstance(key_val, bool):
            try:
                return tuple.__getitem__(base_val, key_val)
            except IndexError:
                return _MISSING
        return _MISSING
    return _MISSING


class RewindMonitor:
    """Installs PEP 669 LINE/INSTRUCTION hooks (3.12+) or sys.settrace fallback (3.10-3.11)."""

    def __init__(
        self,
        scheduler: RewindScheduler,
        *,
        preempt_on: str = "shared-op",
        granularity: str = "full",
        include_paths: list[str | Path] | None = None,
        project_root: str | Path | None = None,
        force_settrace: bool = False,
    ) -> None:
        self.scheduler = scheduler
        self.preempt_on = normalize_preempt_on(preempt_on)
        self.granularity = str(granularity or "full").strip().lower()
        self.project_root = os.path.abspath(os.fspath(project_root)) if project_root else None
        self.include_paths = tuple(os.path.abspath(os.fspath(p)) for p in (include_paths or ()))
        self._real_include_paths = tuple(os.path.realpath(p) for p in self.include_paths)
        self._force_settrace = bool(force_settrace)
        self._use_settrace = False
        self._tool_id: int | None = None
        self._event_flag: int = 0
        self._ignored_file_cache: dict[str, bool] = {}
        self._ignored_code_cache: dict[Any, bool] = {}
        self._loc_cache: dict[tuple[str, int], str] = {}
        self._offset_loc_cache: dict[tuple[int, int], str] = {}
        self._line_loc_cache: dict[tuple[int, int], str] = {}
        self._code_keepalive: set[Any] = set()
        self._instr_line_cache: dict[Any, list[tuple[int, int, int]]] = {}
        self._code_mem_ops: dict[Any, dict[int, tuple[str, Any, Any]]] = {}
        self._code_pure_local: dict[Any, tuple[frozenset[int], frozenset[int]]] = {}
        self._code_shared_ops: dict[Any, frozenset[int]] = {}
        self._in_callback: set[int] = set()
        self._sched_lock = getattr(scheduler, "_sched_lock", None)
        self._os_to_managed = getattr(scheduler, "_os_to_managed", None)

    def _is_ignored_file(self, filename: str) -> bool:
        cached = self._ignored_file_cache.get(filename)
        if cached is not None:
            return cached

        res = self._compute_is_ignored(filename)
        self._ignored_file_cache[filename] = res
        return res

    def _is_ignored_code(self, code: Any) -> bool:
        cached = self._ignored_code_cache.get(code)
        if cached is not None:
            return cached
        res = self._is_ignored_file(code.co_filename)
        self._ignored_code_cache[code] = res
        return res

    def _compute_is_ignored(self, filename: str) -> bool:
        if not filename or filename.startswith("<"):
            return True

        abs_path = os.path.abspath(filename)

        # Always ignore rewindpy itself
        if abs_path == _REWINDPY_DIR or abs_path.startswith(_REWINDPY_DIR + os.sep):
            return True

        # Ignore stdlib
        for sdir in _STDLIB_DIRS:
            if abs_path == sdir or abs_path.startswith(sdir + os.sep):
                # Unless explicitly under site-packages? No, site-packages is also ignored
                return True

        # Ignore virtualenvs, site-packages, pytest, pluggy
        parts = abs_path.split(os.sep)
        for marker in (".venv", "venv", "site-packages", "dist-packages", "_pytest", "pytest", "pluggy"):
            if marker in parts:
                return True

        # If include_paths specified, require file to live under one of them
        # (check both abspath and realpath so symlinked runfiles trees like Bazel work seamlessly).
        if self.include_paths:
            for inc in self.include_paths:
                if abs_path == inc or abs_path.startswith(inc + os.sep):
                    return False
            real_path = os.path.realpath(abs_path)
            for real_inc in self._real_include_paths:
                if real_path == real_inc or real_path.startswith(real_inc + os.sep):
                    return False
            return True

        return False

    def _format_loc(self, filename: str, lineno: int) -> str:
        key = (filename, lineno)
        cached = self._loc_cache.get(key)
        if cached is not None:
            return cached
        loc = normalize_loc(filename, lineno, self.project_root)
        self._loc_cache[key] = loc
        return loc

    def _format_offset_loc(self, code: Any, offset: int) -> str:
        """Cache normalized source locations per (id(code), offset)."""
        key = (id(code), offset)
        cached = self._offset_loc_cache.get(key)
        if cached is not None:
            return cached
        self._code_keepalive.add(code)
        line_number = self._offset_to_line(code, offset)
        loc = self._format_loc(code.co_filename, line_number)
        self._offset_loc_cache[key] = loc
        return loc

    def _format_line_loc(self, code: Any, line_number: int) -> str:
        """Cache normalized source locations per (id(code), line_number)."""
        key = (id(code), line_number)
        cached = self._line_loc_cache.get(key)
        if cached is not None:
            return cached
        self._code_keepalive.add(code)
        loc = self._format_loc(code.co_filename, line_number)
        self._line_loc_cache[key] = loc
        return loc

    def _offset_to_line(self, code: Any, offset: int) -> int:
        ranges = self._instr_line_cache.get(code)
        if ranges is None:
            ranges = [
                (start, end, line)
                for start, end, line in code.co_lines()
                if line is not None
            ]
            self._instr_line_cache[code] = ranges
        for start, end, line in ranges:
            if start <= offset < end:
                return line
        return int(getattr(code, "co_firstlineno", 0) or 0)

    @staticmethod
    def _analyze_code_mem_ops(code: Any) -> dict[int, tuple[str, Any, Any]]:
        mem_ops: dict[int, tuple[str, Any, Any]] = {}
        try:
            instrs = list(dis.get_instructions(code))
        except Exception:
            return mem_ops

        block_stacks: dict[int, list[Any]] = {}
        stack: list[Any] = []
        reachable = True
        kw_names_pending = False

        def _pop_n(stk: list[Any], count: int) -> None:
            for _ in range(count):
                if stk:
                    stk.pop()

        def _apply_effect(stk: list[Any], eff: int, opname: str) -> None:
            if opname in _STACK_CONSUME_AND_PUSH_UNKNOWN:
                pops = max(0, 1 - eff)
                _pop_n(stk, pops)
                stk.append(_UNKNOWN_EXPR)
            elif opname == "UNPACK_SEQUENCE":
                if stk:
                    stk.pop()
                for _ in range(max(0, eff + 1)):
                    stk.append(_UNKNOWN_EXPR)
            elif eff < 0:
                _pop_n(stk, -eff)
            elif eff > 0:
                for _ in range(eff):
                    stk.append(_UNKNOWN_EXPR)

        for instr in instrs:
            offset = instr.offset
            if offset in block_stacks:
                saved = block_stacks[offset]
                if not reachable:
                    stack = list(saved)
                    reachable = True
                elif len(stack) == len(saved):
                    stack = [a if a == b else _UNKNOWN_EXPR for a, b in zip(stack, saved)]
                kw_names_pending = False
            elif not reachable:
                stack = []
                reachable = True
                kw_names_pending = False

            opname = instr.opname
            arg = instr.arg
            argval = instr.argval
            has_jump = instr.opcode in _HAS_JUMP
            fall_eff = _safe_stack_effect(instr.opcode, arg, jump=False if has_jump else None)
            jump_eff = _safe_stack_effect(instr.opcode, arg, jump=True) if has_jump else fall_eff

            if opname in ("LOAD_ATTR", "LOAD_METHOD"):
                base_expr = stack[-1] if stack else _UNKNOWN_EXPR
                is_method = (opname == "LOAD_METHOD") or (
                    sys.version_info >= (3, 12) and ((arg or 0) & 1) != 0
                )
                if is_method:
                    if argval in _KEYED_CONTAINER_METHODS:
                        fallback_op = (
                            "container_read" if argval in _KEYED_READ_METHODS else "container_write"
                        )
                        mem_ops[offset] = (fallback_op, base_expr, "*")
                    elif argval in _CONTAINER_WRITE_METHODS:
                        mem_ops[offset] = ("container_write", base_expr, "*")
                    elif argval in _CONTAINER_READ_METHODS:
                        mem_ops[offset] = ("container_read", base_expr, "*")
                else:
                    mem_ops[offset] = ("attr_read", base_expr, argval)
            elif opname in (
                "CALL",
                "CALL_METHOD",
                "CALL_KW",
                "CALL_FUNCTION",
                "CALL_FUNCTION_KW",
                "CALL_FUNCTION_EX",
            ):
                pops = max(0, 1 - fall_eff)
                if pops >= 2 and len(stack) >= pops:
                    cand = stack[-pops]
                    if (
                        isinstance(cand, tuple)
                        and len(cand) == 4
                        and cand[0] == "bound_method"
                    ):
                        _, bm_base, mname, load_offset = cand
                        is_read = mname in _KEYED_READ_METHODS
                        argc = int(arg or 0)
                        mem_ops.pop(load_offset, None)
                        if (
                            opname in ("CALL", "CALL_METHOD")
                            and not kw_names_pending
                            and argc in (1, 2)
                            and len(stack) >= argc
                        ):
                            key_expr = stack[-argc]
                            if key_expr != _UNKNOWN_EXPR:
                                mem_ops[offset] = (
                                    "subscr_read" if is_read else "subscr_write",
                                    bm_base,
                                    key_expr,
                                )
                            else:
                                mem_ops[offset] = (
                                    "container_read" if is_read else "container_write",
                                    bm_base,
                                    "*",
                                )
                        else:
                            mem_ops[offset] = (
                                "container_read" if is_read else "container_write",
                                bm_base,
                                "*",
                            )
            elif opname in ("STORE_ATTR", "DELETE_ATTR"):
                base_expr = stack[-1] if stack else _UNKNOWN_EXPR
                mem_ops[offset] = ("attr_write", base_expr, argval)
            elif opname == "BINARY_SUBSCR" or (opname == "BINARY_OP" and arg == 26):
                base_expr = stack[-2] if len(stack) >= 2 else _UNKNOWN_EXPR
                key_expr = stack[-1] if len(stack) >= 1 else _UNKNOWN_EXPR
                mem_ops[offset] = ("subscr_read", base_expr, key_expr)
            elif opname in ("STORE_SUBSCR", "DELETE_SUBSCR"):
                base_expr = stack[-2] if len(stack) >= 2 else _UNKNOWN_EXPR
                key_expr = stack[-1] if len(stack) >= 1 else _UNKNOWN_EXPR
                mem_ops[offset] = ("subscr_write", base_expr, key_expr)
            elif opname == "CONTAINS_OP":
                base_expr = stack[-1] if len(stack) >= 1 else _UNKNOWN_EXPR
                key_expr = stack[-2] if len(stack) >= 2 else _UNKNOWN_EXPR
                mem_ops[offset] = ("subscr_read", base_expr, key_expr)
            elif opname in ("STORE_GLOBAL", "DELETE_GLOBAL"):
                mem_ops[offset] = ("global_write", None, argval)
            elif opname == "LOAD_GLOBAL":
                mem_ops[offset] = ("global_read", None, argval)

            if has_jump and isinstance(argval, int) and argval > offset and argval not in block_stacks:
                j_stack = list(stack)
                _apply_effect(j_stack, jump_eff, opname)
                block_stacks[argval] = j_stack

            if opname in (
                "LOAD_FAST",
                "LOAD_FAST_BORROW",
                "LOAD_FAST_CHECK",
                "LOAD_FAST_AND_CLEAR",
                "LOAD_DEREF",
                "LOAD_CLASSDEREF",
            ):
                stack.append(("local", argval))
            elif opname in ("LOAD_FAST_LOAD_FAST", "LOAD_FAST_BORROW_LOAD_FAST_BORROW"):
                a, b = argval
                stack.append(("local", a))
                stack.append(("local", b))
            elif opname == "STORE_FAST_LOAD_FAST":
                _, b = argval
                if stack:
                    stack.pop()
                stack.append(("local", b))
            elif opname == "LOAD_GLOBAL":
                if fall_eff == 2:
                    stack.append(_UNKNOWN_EXPR)
                stack.append(("global", argval))
            elif opname in ("LOAD_CONST", "LOAD_SMALL_INT"):
                stack.append(("const", argval))
            elif opname == "COPY":
                idx = int(arg or 1)
                item = stack[-idx] if 1 <= idx <= len(stack) else _UNKNOWN_EXPR
                stack.append(item)
            elif opname == "DUP_TOP":
                stack.append(stack[-1] if stack else _UNKNOWN_EXPR)
            elif opname == "SWAP":
                idx = int(arg or 1)
                if 2 <= idx <= len(stack):
                    stack[-1], stack[-idx] = stack[-idx], stack[-1]
            elif opname == "ROT_TWO":
                if len(stack) >= 2:
                    stack[-1], stack[-2] = stack[-2], stack[-1]
            elif opname in ("LOAD_ATTR", "LOAD_METHOD"):
                is_method = (opname == "LOAD_METHOD") or (
                    sys.version_info >= (3, 12) and ((arg or 0) & 1) != 0
                )
                if is_method:
                    base_expr = stack.pop() if stack else _UNKNOWN_EXPR
                    if argval in _KEYED_CONTAINER_METHODS:
                        stack.append(("bound_method", base_expr, argval, offset))
                    else:
                        stack.append(_UNKNOWN_EXPR)
                    if fall_eff == 1:
                        stack.append(_UNKNOWN_EXPR)
                else:
                    base_expr = stack.pop() if stack else _UNKNOWN_EXPR
                    stack.append(("attr", base_expr, argval))
            elif opname == "BINARY_SUBSCR" or (opname == "BINARY_OP" and arg == 26):
                key_expr = stack.pop() if stack else _UNKNOWN_EXPR
                base_expr = stack.pop() if stack else _UNKNOWN_EXPR
                stack.append(("subscr", base_expr, key_expr))
            else:
                _apply_effect(stack, fall_eff, opname)

            if opname == "KW_NAMES":
                kw_names_pending = True
            elif opname in ("CALL", "CALL_METHOD", "CALL_KW", "CALL_FUNCTION_EX"):
                kw_names_pending = False

            if opname in _UNCONDITIONAL_TERM_OPS:
                reachable = False
                kw_names_pending = False

        return mem_ops

    @staticmethod
    def _analyze_code_pure_local(code: Any) -> tuple[frozenset[int], frozenset[int]]:
        """Identify instruction offsets and lines that perform strictly pure-local operations."""
        pure_offsets: set[int] = set()
        line_stats: dict[int, list[bool]] = {}
        try:
            instrs = list(dis.get_instructions(code))
            line_ranges = [
                (start, end, line)
                for start, end, line in code.co_lines()
                if line is not None
            ]
        except Exception:
            return frozenset(), frozenset()

        r_idx = 0
        n_ranges = len(line_ranges)
        for instr in instrs:
            offset = instr.offset
            opname = instr.opname
            is_pure = (opname in _PURE_LOCAL_OPNAMES) or (
                opname == "BINARY_OP" and instr.arg != 26
            )
            if is_pure:
                pure_offsets.add(offset)

            while r_idx < n_ranges and line_ranges[r_idx][1] <= offset:
                r_idx += 1
            if r_idx < n_ranges and line_ranges[r_idx][0] <= offset < line_ranges[r_idx][1]:
                line = line_ranges[r_idx][2]
                flags = line_stats.get(line)
                if flags is None:
                    line_stats[line] = [is_pure, opname != "RESUME"]
                else:
                    if not is_pure:
                        flags[0] = False
                    if opname != "RESUME":
                        flags[1] = True

        pure_lines = frozenset(
            line
            for line, (all_pure, has_non_resume) in line_stats.items()
            if all_pure and has_non_resume
        )
        return frozenset(pure_offsets), pure_lines

    def _code_pure_local_for(self, code: Any) -> tuple[frozenset[int], frozenset[int]]:
        cached = self._code_pure_local.get(code)
        if cached is None:
            cached = self._analyze_code_pure_local(code)
            self._code_pure_local[code] = cached
        return cached

    @staticmethod
    def _analyze_code_shared_ops(code: Any) -> frozenset[int]:
        """Identify instruction offsets that access potentially shared attributes, globals, or subscripts."""
        try:
            instrs = list(dis.get_instructions(code))
        except Exception:
            return frozenset()
        mutated_derefs = {
            instr.argval
            for instr in instrs
            if instr.opname in ("STORE_DEREF", "DELETE_DEREF")
        }
        return frozenset(
            instr.offset
            for instr in instrs
            if instr.opname in _SHARED_PREEMPT_OPNAMES
            or (instr.opname == "BINARY_OP" and instr.arg == 26)
            or (instr.opname in _DEREF_LOAD_OPNAMES and instr.argval in mutated_derefs)
        )

    def _code_shared_ops_for(self, code: Any) -> frozenset[int]:
        cached = self._code_shared_ops.get(code)
        if cached is None:
            cached = self._analyze_code_shared_ops(code)
            self._code_shared_ops[code] = cached
        return cached

    def _code_mem_ops_for(self, code: Any) -> dict[int, tuple[str, Any, Any]]:
        cached = self._code_mem_ops.get(code)
        if cached is None:
            cached = self._analyze_code_mem_ops(code)
            self._code_mem_ops[code] = cached
        return cached

    def _normalize_race_sub_key(self, raw_key: Any) -> Any:
        if raw_key is _MISSING:
            return "*"
        if _is_race_key_primitive(raw_key):
            return raw_key
        if isinstance(raw_key, (slice, list, dict, set)):
            return "*"
        try:
            hash(raw_key)
        except TypeError:
            return "*"
        return self.scheduler.alloc_race_obj_id(raw_key, type(raw_key).__name__)

    def _race_monitoring_active(self) -> bool:
        return bool(
            self.scheduler.detect_races
            or getattr(self.scheduler, "detect_check_then_act", False)
        )

    def _can_skip_race_check(self) -> bool:
        if getattr(self.scheduler, "_in_turbo_prefix", False):
            return True
        if self.scheduler._next_tid <= 1:
            return True
        return self.scheduler.live_thread_count <= 1 and not getattr(
            self.scheduler, "_has_unjoined_finished_threads", True
        )

    def _handle_race_instruction(self, code: Any, offset: int, frame: Any) -> bool:
        if not self._race_monitoring_active():
            return False
        mem_op = self._code_mem_ops_for(code).get(offset)
        if mem_op is None:
            return False
        if self._can_skip_race_check():
            return True

        op_kind, base_expr, attr_or_key_expr = mem_op

        if op_kind in ("global_read", "global_write"):
            name = attr_or_key_expr
            if not isinstance(name, str) or (name.startswith("__") and name.endswith("__")):
                return True
            f_globals = frame.f_globals
            mod_name = f_globals.get("__name__", "") or ""
            if _is_ignored_mod(mod_name):
                return True
            if op_kind == "global_read":
                if name not in f_globals:
                    return True
                if isinstance(f_globals[name], _IGNORED_OBJ_TYPES):
                    return True
            loc = self._format_offset_loc(code, offset)
            mod_id = self.scheduler.alloc_race_obj_id(f_globals, "mod")
            obj_key = ("global", mod_id, name)
            obj_label = f"global:{mod_name}.{name}" if mod_name else f"global:{name}"
            self.scheduler.record_mem_access(obj_key, obj_label, op_kind == "global_write", loc)
            return True

        if op_kind in ("attr_read", "attr_write"):
            base_obj = _eval_mem_expr(base_expr, frame)
            if base_obj is _MISSING or base_obj is None:
                return True
            if (
                isinstance(base_obj, _IGNORED_OBJ_TYPES)
                or isinstance(base_obj, _CONTAINER_TYPES)
                or isinstance(base_obj, (frozenset, tuple))
                or isinstance(base_obj, _PRIMITIVE_TYPES)
            ):
                return True
            mod_name = getattr(type(base_obj), "__module__", "") or ""
            if _is_ignored_mod(mod_name) or mod_name == "_thread":
                return True
            attr_name = attr_or_key_expr
            if not isinstance(attr_name, str):
                return True
            if op_kind == "attr_read":
                if attr_name.startswith("__") and attr_name.endswith("__"):
                    return True
                try:
                    static_val = inspect.getattr_static(base_obj, attr_name, None)
                except Exception:
                    static_val = None
                if isinstance(static_val, _ATTR_SKIP_STATIC_TYPES):
                    return True
            loc = self._format_offset_loc(code, offset)
            obj_id = self.scheduler.alloc_race_obj_id(base_obj, type(base_obj).__name__)
            obj_key = ("attr", obj_id, attr_name)
            obj_label = f"{obj_id}.{attr_name}"
            self.scheduler.record_mem_access(obj_key, obj_label, op_kind == "attr_write", loc)
            return True

        if op_kind in ("subscr_read", "subscr_write", "container_read", "container_write"):
            base_obj = _eval_mem_expr(base_expr, frame)
            if base_obj is _MISSING or not isinstance(base_obj, _CONTAINER_TYPES):
                return True
            if base_obj is frame.f_globals:
                return True
            mod_name = getattr(type(base_obj), "__module__", "") or ""
            if _is_ignored_mod(mod_name):
                return True
            loc = self._format_offset_loc(code, offset)
            cid = self.scheduler.alloc_race_obj_id(base_obj, type(base_obj).__name__)
            if op_kind in ("container_read", "container_write"):
                k: Any = "*"
            else:
                k = self._normalize_race_sub_key(_eval_mem_expr(attr_or_key_expr, frame))
            obj_key = ("subscr", cid, k)
            obj_label = f"{cid}[*]" if k == "*" else f"{cid}[{k!r}]"
            is_write = op_kind in ("subscr_write", "container_write")
            self.scheduler.record_mem_access(
                obj_key, obj_label, is_write, loc, container_id=cid, sub_key=k
            )
            return True

        return True

    def _report_unmanaged_and_abort(
        self, ident: int, filename: str, line_number: int, func_name: str
    ) -> None:
        self._in_callback.add(ident)
        try:
            self.scheduler.report_unmanaged_thread(ident, filename, line_number, func_name)
            raise RewindAbortError()
        finally:
            self._in_callback.discard(ident)

    def _maybe_yield_step(
        self,
        *,
        ident: int,
        op: str,
        code: Any,
        line_number: int,
        offset: int | None = None,
    ) -> None:
        if self.scheduler.live_thread_count <= 1:
            try:
                self.scheduler._progress_counter += 1
            except AttributeError:
                self.scheduler._progress_counter = 1
            if self.scheduler.gc_chaos:
                self._in_callback.add(ident)
                try:
                    loc = (
                        self._format_offset_loc(code, offset)
                        if offset is not None
                        else self._format_line_loc(code, line_number)
                    )
                    self.scheduler.maybe_run_gc_chaos(loc=loc)
                finally:
                    self._in_callback.discard(ident)
            return

        self._in_callback.add(ident)
        try:
            loc = (
                self._format_offset_loc(code, offset)
                if offset is not None
                else self._format_line_loc(code, line_number)
            )
            self.scheduler.yield_point(op=op, loc=loc, kind="STEP")
        finally:
            self._in_callback.discard(ident)

    def _matches_conflict_site(self, loc: str) -> bool:
        sites = self.scheduler.conflict_sites
        return bool(sites) and any(site in loc for site in sites)

    def _is_internal_thread(self, ident: int) -> bool:
        return bool(
            ident == self.scheduler.watchdog_ident
            or (
                hasattr(self.scheduler, "is_internal_os_thread")
                and self.scheduler.is_internal_os_thread(ident)
            )
        )

    def _record_race_instruction(
        self, ident: int, code: Any, offset: int, frame: Any
    ) -> bool:
        self._in_callback.add(ident)
        try:
            return self._handle_race_instruction(code, offset, frame)
        finally:
            self._in_callback.discard(ident)

    def _on_line(self, code: Any, line_number: int) -> Any:
        ignored_cache = self._ignored_code_cache
        ignored = ignored_cache.get(code)
        if ignored is None:
            ignored = self._is_ignored_code(code)
        if ignored:
            return _MONITORING_DISABLE
        if self.granularity == "sync":
            return _MONITORING_DISABLE

        ident = _orig_get_ident()
        in_cb = self._in_callback
        if ident in in_cb:
            return None
        sched = self.scheduler
        if ident == sched.watchdog_ident or ident in _INTERNAL_OS_IDENTS:
            return _MONITORING_DISABLE
        sched_lock = self._sched_lock
        if sched_lock is not None and sched_lock.owner_tid == ident:
            return None

        os_to_managed = self._os_to_managed
        if os_to_managed is not None:
            if ident not in os_to_managed:
                self._report_unmanaged_and_abort(ident, code.co_filename, line_number, code.co_name)
        elif not sched.is_managed_os_thread(ident):
            self._report_unmanaged_and_abort(ident, code.co_filename, line_number, code.co_name)

        gc_chaos = sched.gc_chaos
        if not gc_chaos:
            pure_entry = self._code_pure_local.get(code)
            if pure_entry is None:
                pure_entry = self._code_pure_local_for(code)
            if line_number in pure_entry[1]:
                conflict_sites = sched.conflict_sites
                if not conflict_sites or not self._matches_conflict_site(
                    self._format_line_loc(code, line_number)
                ):
                    return _MONITORING_DISABLE

        if sched.live_thread_count <= 1 and not gc_chaos:
            sched._progress_counter += 1
            return None

        self._maybe_yield_step(ident=ident, op="line", code=code, line_number=line_number)
        return None

    def _on_instruction(self, code: Any, instruction_offset: int) -> Any:
        ignored_cache = self._ignored_code_cache
        ignored = ignored_cache.get(code)
        if ignored is None:
            ignored = self._is_ignored_code(code)
        if ignored:
            return _MONITORING_DISABLE

        ident = _orig_get_ident()
        in_cb = self._in_callback
        if ident in in_cb:
            return None
        sched = self.scheduler
        if ident == sched.watchdog_ident or ident in _INTERNAL_OS_IDENTS:
            return _MONITORING_DISABLE
        sched_lock = self._sched_lock
        if sched_lock is not None and sched_lock.owner_tid == ident:
            return None

        race_active = sched.detect_races or getattr(sched, "detect_check_then_act", False)
        preempt_on = self.preempt_on
        if preempt_on == "line" or self.granularity == "sync":
            if not race_active:
                return _MONITORING_DISABLE
            mem_ops = self._code_mem_ops.get(code)
            if mem_ops is None:
                mem_ops = self._code_mem_ops_for(code)
            if instruction_offset not in mem_ops:
                return _MONITORING_DISABLE
            if self._can_skip_race_check():
                return None
            try:
                frame = sys._getframe(1)
            except ValueError:
                return None
            has_mem_op = self._record_race_instruction(ident, code, instruction_offset, frame)
            return None if has_mem_op else _MONITORING_DISABLE

        os_to_managed = self._os_to_managed
        if os_to_managed is not None:
            if ident not in os_to_managed:
                self._report_unmanaged_and_abort(
                    ident,
                    code.co_filename,
                    self._offset_to_line(code, instruction_offset),
                    code.co_name,
                )
        elif not sched.is_managed_os_thread(ident):
            self._report_unmanaged_and_abort(
                ident,
                code.co_filename,
                self._offset_to_line(code, instruction_offset),
                code.co_name,
            )

        gc_chaos = sched.gc_chaos
        conflict_sites = sched.conflict_sites
        if preempt_on == "shared-op":
            shared_ops = self._code_shared_ops.get(code)
            if shared_ops is None:
                shared_ops = self._code_shared_ops_for(code)
            is_shared = instruction_offset in shared_ops
            if not is_shared and not conflict_sites and not race_active and not gc_chaos:
                return _MONITORING_DISABLE
            is_conflict = bool(conflict_sites) and self._matches_conflict_site(
                self._format_offset_loc(code, instruction_offset)
            )
            has_race_op = False
            if race_active:
                mem_ops = self._code_mem_ops.get(code)
                if mem_ops is None:
                    mem_ops = self._code_mem_ops_for(code)
                has_race_op = instruction_offset in mem_ops
                if has_race_op and not sched._in_turbo_prefix and not self._can_skip_race_check():
                    try:
                        frame = sys._getframe(1)
                    except ValueError:
                        frame = None
                    if frame is not None:
                        self._record_race_instruction(ident, code, instruction_offset, frame)
            if not is_shared and not is_conflict and not gc_chaos:
                return None if has_race_op else _MONITORING_DISABLE
            if sched.live_thread_count <= 1 and not gc_chaos:
                sched._progress_counter += 1
                return None
            self._maybe_yield_step(
                ident=ident,
                op="shared_op",
                code=code,
                line_number=0,
                offset=instruction_offset,
            )
            return None

        has_race_op = False
        if race_active:
            mem_ops = self._code_mem_ops.get(code)
            if mem_ops is None:
                mem_ops = self._code_mem_ops_for(code)
            has_race_op = instruction_offset in mem_ops
        if not gc_chaos and not has_race_op:
            pure_entry = self._code_pure_local.get(code)
            if pure_entry is None:
                pure_entry = self._code_pure_local_for(code)
            if instruction_offset in pure_entry[0]:
                if not conflict_sites or not self._matches_conflict_site(
                    self._format_offset_loc(code, instruction_offset)
                ):
                    return _MONITORING_DISABLE

        if has_race_op and not sched._in_turbo_prefix and not self._can_skip_race_check():
            try:
                frame = sys._getframe(1)
            except ValueError:
                frame = None
            if frame is not None:
                self._record_race_instruction(ident, code, instruction_offset, frame)

        if sched.live_thread_count <= 1 and not gc_chaos:
            sched._progress_counter += 1
            return None

        self._maybe_yield_step(
            ident=ident,
            op="instr",
            code=code,
            line_number=0,
            offset=instruction_offset,
        )
        return None

    def _trace_dispatch(self, frame: Any, event: str, arg: Any) -> Any:
        if not self._use_settrace or event != "call":
            return None
        if self._is_ignored_code(frame.f_code):
            return None
        ident = _orig.orig_get_ident()
        if self._is_internal_thread(ident):
            return None
        if self.preempt_on in ("shared-op", "instruction") or self._race_monitoring_active():
            frame.f_trace_opcodes = True
        return self._trace_local

    def _trace_local(self, frame: Any, event: str, arg: Any) -> Any:
        if not self._use_settrace:
            return None
        if event not in ("line", "opcode"):
            return self._trace_local
        code = frame.f_code
        if self._is_ignored_code(code):
            return None
        ident = _orig.orig_get_ident()
        if ident in self._in_callback:
            return self._trace_local
        if self._is_internal_thread(ident):
            return None
        if self.scheduler._sched_lock_owner_tid == ident:
            return self._trace_local
        race_active = self._race_monitoring_active()
        if event == "opcode":
            if race_active and not self._can_skip_race_check():
                self._record_race_instruction(ident, code, frame.f_lasti, frame)
            if self.granularity == "sync":
                return self._trace_local
            if self.preempt_on in ("shared-op", "instruction"):
                if not self.scheduler.is_managed_os_thread(ident):
                    self._report_unmanaged_and_abort(
                        ident, code.co_filename, frame.f_lineno, code.co_name
                    )
                offset = frame.f_lasti
                is_conflict = bool(self.scheduler.conflict_sites) and self._matches_conflict_site(
                    self._format_offset_loc(code, offset)
                )
                if self.preempt_on == "shared-op":
                    if (
                        offset in self._code_shared_ops_for(code)
                        or is_conflict
                        or (self.scheduler.gc_chaos and self.scheduler.live_thread_count <= 1)
                    ):
                        self._maybe_yield_step(
                            ident=ident,
                            op="shared_op",
                            code=code,
                            line_number=frame.f_lineno,
                            offset=offset,
                        )
                else:
                    pure_offsets, _ = self._code_pure_local_for(code)
                    if offset not in pure_offsets or is_conflict:
                        self._maybe_yield_step(
                            ident=ident,
                            op="instr",
                            code=code,
                            line_number=frame.f_lineno,
                            offset=offset,
                        )
            return self._trace_local
        if self.preempt_on in ("shared-op", "instruction") or race_active:
            frame.f_trace_opcodes = True
        if self.granularity == "sync":
            return self._trace_local
        line_number = frame.f_lineno
        if not self.scheduler.is_managed_os_thread(ident):
            self._report_unmanaged_and_abort(ident, code.co_filename, line_number, code.co_name)
        if self.preempt_on in ("shared-op", "instruction"):
            return self._trace_local
        self._maybe_yield_step(ident=ident, op="line", code=code, line_number=line_number)
        return self._trace_local

    def _start_monitoring(self) -> None:
        m = sys.monitoring
        chosen_id: int | None = None
        for candidate in (4, 5, 3, 2, 1, 0):
            try:
                m.use_tool_id(candidate, "rewindpy")
                chosen_id = candidate
                break
            except ValueError:
                continue
        if chosen_id is None:
            raise RuntimeError("No free sys.monitoring tool_id available for rewindpy")

        self._tool_id = chosen_id
        if self.granularity == "sync":
            self._event_flag = m.events.INSTRUCTION
            m.register_callback(chosen_id, m.events.INSTRUCTION, self._on_instruction)
        elif self.preempt_on in ("instruction", "shared-op"):
            self._event_flag = m.events.INSTRUCTION
            m.register_callback(chosen_id, m.events.INSTRUCTION, self._on_instruction)
        elif self._race_monitoring_active():
            self._event_flag = m.events.LINE | m.events.INSTRUCTION
            m.register_callback(chosen_id, m.events.LINE, self._on_line)
            m.register_callback(chosen_id, m.events.INSTRUCTION, self._on_instruction)
        else:
            self._event_flag = m.events.LINE
            m.register_callback(chosen_id, m.events.LINE, self._on_line)

        m.set_events(chosen_id, self._event_flag)
        m.restart_events()

    def _start_settrace(self) -> None:
        self._use_settrace = True
        threading.settrace(self._trace_dispatch)
        sys.settrace(self._trace_dispatch)

    def start(self) -> None:
        if self.granularity == "sync" and not self._race_monitoring_active():
            return
        if not self._force_settrace and hasattr(sys, "monitoring"):
            self._start_monitoring()
        else:
            self._start_settrace()

    def stop(self) -> None:
        if self._use_settrace:
            self._use_settrace = False
            try:
                sys.settrace(None)
            finally:
                threading.settrace(None)

        if self._tool_id is None:
            return
        m = sys.monitoring
        tid = self._tool_id
        self._tool_id = None
        try:
            m.set_events(tid, 0)
            if self._event_flag & m.events.LINE:
                m.register_callback(tid, m.events.LINE, None)
            if self._event_flag & m.events.INSTRUCTION:
                m.register_callback(tid, m.events.INSTRUCTION, None)
            self._event_flag = 0
            m.restart_events()
        finally:
            try:
                m.free_tool_id(tid)
            except Exception:
                pass
