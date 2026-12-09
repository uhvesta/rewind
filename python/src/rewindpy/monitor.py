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
from .protocol import normalize_loc
from .scheduler import RewindAbortError, RewindScheduler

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
        preempt_on: str = "line",
        granularity: str = "full",
        include_paths: list[str | Path] | None = None,
        project_root: str | Path | None = None,
        force_settrace: bool = False,
    ) -> None:
        self.scheduler = scheduler
        self.preempt_on = preempt_on
        self.granularity = str(granularity or "full").strip().lower()
        self.project_root = os.path.abspath(os.fspath(project_root)) if project_root else None
        self.include_paths = tuple(os.path.abspath(os.fspath(p)) for p in (include_paths or ()))
        self._force_settrace = bool(force_settrace)
        self._use_settrace = False
        self._tool_id: int | None = None
        self._event_flag: int = 0
        self._ignored_file_cache: dict[str, bool] = {}
        self._loc_cache: dict[tuple[str, int], str] = {}
        self._instr_line_cache: dict[Any, list[tuple[int, int, int]]] = {}
        self._code_mem_ops: dict[Any, dict[int, tuple[str, Any, Any]]] = {}
        self._in_callback: set[int] = set()

    def _is_ignored_file(self, filename: str) -> bool:
        cached = self._ignored_file_cache.get(filename)
        if cached is not None:
            return cached

        res = self._compute_is_ignored(filename)
        self._ignored_file_cache[filename] = res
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
        if self.include_paths:
            for inc in self.include_paths:
                if abs_path == inc or abs_path.startswith(inc + os.sep):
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
            elif not reachable:
                stack = []
                reachable = True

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
                    if argval in _CONTAINER_WRITE_METHODS:
                        mem_ops[offset] = ("container_write", base_expr, "*")
                    elif argval in _CONTAINER_READ_METHODS:
                        mem_ops[offset] = ("container_read", base_expr, "*")
                else:
                    mem_ops[offset] = ("attr_read", base_expr, argval)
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
                    if stack:
                        stack.pop()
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

            if opname in _UNCONDITIONAL_TERM_OPS:
                reachable = False

        return mem_ops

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

    def _handle_race_instruction(self, code: Any, offset: int, frame: Any) -> bool:
        if not self.scheduler.detect_races:
            return False
        mem_op = self._code_mem_ops_for(code).get(offset)
        if mem_op is None:
            return False
        if self.scheduler._next_tid <= 1:
            return True

        op_kind, base_expr, attr_or_key_expr = mem_op
        line_number = frame.f_lineno or self._offset_to_line(code, offset)
        loc = self._format_loc(code.co_filename, line_number)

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

    def _handle_step_event(
        self,
        *,
        filename: str,
        line_number: int,
        func_name: str,
        op: str,
        ident: int,
    ) -> None:
        self._in_callback.add(ident)
        try:
            if not self.scheduler.is_managed_os_thread(ident):
                self.scheduler.report_unmanaged_thread(ident, filename, line_number, func_name)
                raise RewindAbortError()

            if self.scheduler.live_thread_count <= 1:
                if self.scheduler.gc_chaos:
                    loc = self._format_loc(filename, line_number)
                    self.scheduler.maybe_run_gc_chaos(loc=loc)
                return

            loc = self._format_loc(filename, line_number)
            self.scheduler.yield_point(op=op, loc=loc, kind="STEP")
        finally:
            self._in_callback.discard(ident)

    def _on_line(self, code: Any, line_number: int) -> Any:
        filename = code.co_filename
        if self._is_ignored_file(filename):
            return sys.monitoring.DISABLE

        ident = _orig.orig_get_ident()
        if ident in self._in_callback:
            return None

        if ident == self.scheduler.watchdog_ident:
            return sys.monitoring.DISABLE

        if self.scheduler._sched_lock_owner_tid == ident:
            return None

        self._handle_step_event(
            filename=filename,
            line_number=line_number,
            func_name=code.co_name,
            op="line",
            ident=ident,
        )
        return None

    def _on_instruction(self, code: Any, instruction_offset: int) -> Any:
        filename = code.co_filename
        if self._is_ignored_file(filename):
            return sys.monitoring.DISABLE

        ident = _orig.orig_get_ident()
        if ident in self._in_callback:
            return None

        if ident == self.scheduler.watchdog_ident:
            return sys.monitoring.DISABLE

        if self.scheduler._sched_lock_owner_tid == ident:
            return None

        if self.preempt_on != "instruction" or self.granularity == "sync":
            if not self.scheduler.detect_races:
                return sys.monitoring.DISABLE
            self._in_callback.add(ident)
            try:
                try:
                    frame = sys._getframe(1)
                except ValueError:
                    return None
                has_mem_op = self._handle_race_instruction(code, instruction_offset, frame)
            finally:
                self._in_callback.discard(ident)
            return None if has_mem_op else sys.monitoring.DISABLE

        line_number = self._offset_to_line(code, instruction_offset)
        if self.scheduler.detect_races:
            self._in_callback.add(ident)
            try:
                try:
                    frame = sys._getframe(1)
                except ValueError:
                    frame = None
                if frame is not None:
                    self._handle_race_instruction(code, instruction_offset, frame)
            finally:
                self._in_callback.discard(ident)
        self._handle_step_event(
            filename=filename,
            line_number=line_number,
            func_name=code.co_name,
            op="instr",
            ident=ident,
        )
        return None

    def _trace_dispatch(self, frame: Any, event: str, arg: Any) -> Any:
        if not self._use_settrace or event != "call":
            return None
        filename = frame.f_code.co_filename
        if self._is_ignored_file(filename):
            return None
        ident = _orig.orig_get_ident()
        if ident == self.scheduler.watchdog_ident:
            return None
        return self._trace_local

    def _trace_local(self, frame: Any, event: str, arg: Any) -> Any:
        if not self._use_settrace:
            return None
        if event not in ("line", "opcode"):
            return self._trace_local
        code = frame.f_code
        filename = code.co_filename
        if self._is_ignored_file(filename):
            return None
        ident = _orig.orig_get_ident()
        if ident in self._in_callback:
            return self._trace_local
        if ident == self.scheduler.watchdog_ident:
            return None
        if self.scheduler._sched_lock_owner_tid == ident:
            return self._trace_local
        if event == "opcode":
            if self.scheduler.detect_races:
                self._in_callback.add(ident)
                try:
                    self._handle_race_instruction(code, frame.f_lasti, frame)
                finally:
                    self._in_callback.discard(ident)
            return self._trace_local
        if self.scheduler.detect_races:
            frame.f_trace_opcodes = True
        if self.granularity == "sync":
            return self._trace_local
        self._handle_step_event(
            filename=filename,
            line_number=frame.f_lineno,
            func_name=code.co_name,
            op="line",
            ident=ident,
        )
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
        elif self.preempt_on == "instruction":
            self._event_flag = m.events.INSTRUCTION
            m.register_callback(chosen_id, m.events.INSTRUCTION, self._on_instruction)
        elif self.scheduler.detect_races:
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
        if self.granularity == "sync" and not self.scheduler.detect_races:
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
