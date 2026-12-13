"""Live backward crash slicer for Python tracebacks before unwinding."""

from __future__ import annotations

import builtins
import dis
import inspect
import os
import sys
import sysconfig
import types
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Sequence

from . import _orig
from .bytecode_engine import (
    ACTION_DISABLE,
    ACTION_MEM_TRACE,
    ACTION_RMW_COMMIT,
    ACTION_SHARED_PREEMPT,
    DecodedInstruction,
    ExceptionTableEntry,
    decode_co_code,
    decode_exception_table,
)
from .native_bridge import (
    FLAG_WRITE,
    MemEvent,
    NativeRingBuffer,
    get_default_ring,
    stable_key_hash,
)
from .protocol import normalize_loc

_MISSING = object()
_REWINDPY_DIR = os.path.dirname(os.path.abspath(__file__))
_REWINDPY_REAL_DIR = os.path.realpath(_REWINDPY_DIR)
_STDLIB_DIRS: tuple[str, ...] = tuple(
    dict.fromkeys(
        d
        for p in (
            sysconfig.get_path("stdlib"),
            sysconfig.get_path("platstdlib"),
            os.path.dirname(os.__file__),
        )
        if p
        for d in (os.path.abspath(p), os.path.realpath(p))
    )
)
_IGNORED_PATH_MARKERS: frozenset[str] = frozenset(
    {".venv", "venv", "site-packages", "dist-packages", "_pytest", "pytest", "pluggy"}
)

_HAS_JUMP: frozenset[int] = frozenset(
    getattr(dis, "hasjrel", ())
) | frozenset(getattr(dis, "hasjabs", ()))

_CONDITIONAL_JUMP_OPS: frozenset[str] = frozenset(
    {
        "POP_JUMP_IF_FALSE",
        "POP_JUMP_IF_TRUE",
        "POP_JUMP_FORWARD_IF_FALSE",
        "POP_JUMP_FORWARD_IF_TRUE",
        "POP_JUMP_BACKWARD_IF_FALSE",
        "POP_JUMP_BACKWARD_IF_TRUE",
        "POP_JUMP_IF_NONE",
        "POP_JUMP_IF_NOT_NONE",
        "POP_JUMP_FORWARD_IF_NONE",
        "POP_JUMP_FORWARD_IF_NOT_NONE",
        "POP_JUMP_BACKWARD_IF_NONE",
        "POP_JUMP_BACKWARD_IF_NOT_NONE",
        "JUMP_IF_FALSE_OR_POP",
        "JUMP_IF_TRUE_OR_POP",
    }
)

_LOAD_FAST_SINGLE_OPS: frozenset[str] = frozenset(
    {
        "LOAD_FAST",
        "LOAD_FAST_BORROW",
        "LOAD_FAST_CHECK",
        "LOAD_FAST_AND_CLEAR",
    }
)

_LOAD_FAST_PAIR_OPS: frozenset[str] = frozenset(
    {
        "LOAD_FAST_LOAD_FAST",
        "LOAD_FAST_BORROW_LOAD_FAST_BORROW",
    }
)

_DEREF_LOAD_OPS: frozenset[str] = frozenset(
    {
        "LOAD_DEREF",
        "LOAD_CLASSDEREF",
        "LOAD_FROM_DICT_OR_DEREF",
    }
)

_SKIP_GLOBAL_TYPES = (
    types.ModuleType,
    types.FunctionType,
    types.BuiltinFunctionType,
    types.MethodType,
    types.CodeType,
    types.WrapperDescriptorType,
    types.MethodWrapperType,
    type,
)

_SAFE_PRIMITIVE_TYPES = (
    type(None),
    bool,
    int,
    float,
    complex,
    str,
    bytes,
)

_MAX_REPR_LEN = 120
_MAX_CONTAINER_ITEMS = 8

# Sentinel node tags
_NODE_UNKNOWN = ("unknown",)
_NODE_NULL = ("null",)


@dataclass(slots=True)
class SharedReadSite:
    file: str
    line: int
    function: str
    offset: int
    opname: str
    kind: str
    expr: str
    obj_id: int | None = None
    key_hash: int | None = None
    live_value_repr: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "file": self.file,
            "line": self.line,
            "function": self.function,
            "offset": self.offset,
            "opname": self.opname,
            "kind": self.kind,
            "expr": self.expr,
            "obj_id": self.obj_id,
            "key_hash": self.key_hash,
            "live_value_repr": self.live_value_repr,
        }


@dataclass(slots=True)
class RecentWriterSite:
    tid: int
    step: int
    code_id_low: int
    offset: int
    kind: int
    obj_id: int
    key_hash: int
    label: str = ""
    loc: str = ""

    def to_dict(self) -> dict[str, Any]:
        return {
            "tid": self.tid,
            "step": self.step,
            "code_id_low": self.code_id_low,
            "offset": self.offset,
            "kind": self.kind,
            "obj_id": self.obj_id,
            "key_hash": self.key_hash,
            "label": self.label,
            "loc": self.loc,
        }


@dataclass(slots=True)
class TargetOffsetSpec:
    file: str
    function: str
    line: int
    offset: int
    role: str

    def to_dict(self) -> dict[str, Any]:
        return {
            "file": self.file,
            "function": self.function,
            "line": self.line,
            "offset": self.offset,
            "role": self.role,
        }


@dataclass(slots=True)
class PythonCrashSlice:
    failing_loc: dict[str, Any]
    exception_type: str
    exception_message: str
    root_vars: list[str]
    pruned_assert_vars: list[str]
    shared_reads: list[SharedReadSite]
    recent_writers: list[RecentWriterSite]
    target_offsets: list[TargetOffsetSpec]
    exception_handlers: list[dict[str, Any]]

    def to_dict(self) -> dict[str, Any]:
        return {
            "failing_loc": dict(self.failing_loc),
            "exception_type": self.exception_type,
            "exception_message": self.exception_message,
            "root_vars": list(self.root_vars),
            "pruned_assert_vars": list(self.pruned_assert_vars),
            "shared_reads": [r.to_dict() for r in self.shared_reads],
            "recent_writers": [w.to_dict() for w in self.recent_writers],
            "target_offsets": [t.to_dict() for t in self.target_offsets],
            "exception_handlers": [dict(h) for h in self.exception_handlers],
        }


def _safe_stack_effect(opcode: int, arg: int | None, jump: bool | None = None) -> int:
    try:
        if opcode >= dis.HAVE_ARGUMENT:
            return int(dis.stack_effect(opcode, int(arg or 0), jump=jump))
        return int(dis.stack_effect(opcode, jump=jump))
    except (ValueError, TypeError):
        return 0


def _instr_line(ins: DecodedInstruction, default_line: int) -> int:
    ln = getattr(ins, "lineno", None)
    if ln is None:
        ln = getattr(ins, "starts_line", None)
    if isinstance(ln, int) and ln > 0:
        return ln
    return default_line


def _build_line_map(
    code: types.CodeType,
    instrs: Sequence[DecodedInstruction],
    fallback_line: int,
) -> dict[int, int]:
    line_map: dict[int, int] = {}
    ranges: list[tuple[int, int, int]] = []
    try:
        for start, end, line in code.co_lines():
            if line is not None and line > 0:
                ranges.append((start, end, line))
    except Exception:
        ranges = []
    r_idx = 0
    n_ranges = len(ranges)
    cur = fallback_line
    for ins in instrs:
        off = ins.offset
        while r_idx < n_ranges and ranges[r_idx][1] <= off:
            r_idx += 1
        if r_idx < n_ranges and ranges[r_idx][0] <= off < ranges[r_idx][1]:
            cur = ranges[r_idx][2]
        else:
            ln = getattr(ins, "lineno", None)
            if ln is None:
                ln = getattr(ins, "starts_line", None)
            if isinstance(ln, int) and ln > 0:
                cur = ln
        line_map[off] = cur
    return line_map


def _safe_key_hash(key: Any) -> int | None:
    if key is _MISSING:
        return None
    try:
        return int(stable_key_hash(key))
    except Exception:
        return None


def _truncate_text(text: str, max_len: int = _MAX_REPR_LEN) -> str:
    if len(text) <= max_len:
        return text
    return text[: max_len - 3] + "..."


def _safe_repr(val: Any, depth: int = 0) -> str | None:
    try:
        if val is _MISSING:
            return None
        vtype = type(val)
        if vtype in _SAFE_PRIMITIVE_TYPES:
            return _truncate_text(repr(val))
        if depth < 2:
            if vtype is list:
                items = [_safe_repr(x, depth + 1) or "<...>" for x in val[:_MAX_CONTAINER_ITEMS]]
                suffix = ", ..." if len(val) > _MAX_CONTAINER_ITEMS else ""
                return _truncate_text("[" + ", ".join(items) + suffix + "]")
            if vtype is tuple:
                items = [_safe_repr(x, depth + 1) or "<...>" for x in val[:_MAX_CONTAINER_ITEMS]]
                if len(val) == 1:
                    return _truncate_text(f"({items[0]},)")
                suffix = ", ..." if len(val) > _MAX_CONTAINER_ITEMS else ""
                return _truncate_text("(" + ", ".join(items) + suffix + ")")
            if vtype is dict:
                parts: list[str] = []
                for idx, (k, v) in enumerate(val.items()):
                    if idx >= _MAX_CONTAINER_ITEMS:
                        parts.append("...")
                        break
                    kr = _safe_repr(k, depth + 1) or "<...>"
                    vr = _safe_repr(v, depth + 1) or "<...>"
                    parts.append(f"{kr}: {vr}")
                return _truncate_text("{" + ", ".join(parts) + "}")
            if vtype is set:
                if not val:
                    return "set()"
                items = []
                for idx, x in enumerate(val):
                    if idx >= _MAX_CONTAINER_ITEMS:
                        items.append("...")
                        break
                    items.append(_safe_repr(x, depth + 1) or "<...>")
                return _truncate_text("{" + ", ".join(items) + "}")
            if vtype is frozenset:
                if not val:
                    return "frozenset()"
                items = []
                for idx, x in enumerate(val):
                    if idx >= _MAX_CONTAINER_ITEMS:
                        items.append("...")
                        break
                    items.append(_safe_repr(x, depth + 1) or "<...>")
                return _truncate_text("frozenset({" + ", ".join(items) + "})")
        return _truncate_text(object.__repr__(val))
    except Exception:
        return None


def _safe_read_attr(base_obj: Any, attr_name: str) -> Any:
    """Read an attribute without invoking properties, __getattr__, or user __getattribute__."""
    if base_obj is _MISSING or not isinstance(attr_name, str):
        return _MISSING
    try:
        try:
            inst_dict = object.__getattribute__(base_obj, "__dict__")
            if isinstance(inst_dict, dict) and attr_name in inst_dict:
                return inst_dict[attr_name]
        except Exception:
            pass
        static_val = inspect.getattr_static(base_obj, attr_name)
        if isinstance(static_val, types.MemberDescriptorType):
            return static_val.__get__(base_obj, type(base_obj))
        if isinstance(static_val, (property, types.GetSetDescriptorType)):
            return _MISSING
        if hasattr(type(static_val), "__get__") and not isinstance(
            static_val, (types.FunctionType, types.BuiltinFunctionType, types.MethodType)
        ):
            return _MISSING
        return static_val
    except Exception:
        return _MISSING


def _safe_read_subscr(base_obj: Any, key_obj: Any, *, is_contains: bool = False) -> Any:
    """Read a built-in container element/membership without running user dunder methods."""
    if base_obj is _MISSING or key_obj is _MISSING:
        return _MISSING
    try:
        btype = type(base_obj)
        ktype = type(key_obj)
        if is_contains:
            if btype in (set, frozenset, dict) and _is_pure_c_hashable(key_obj):
                return key_obj in base_obj
            if btype in (str, bytes) and ktype is btype:
                return key_obj in base_obj
            return _MISSING
        if btype is dict and _is_pure_c_hashable(key_obj):
            return dict.__getitem__(base_obj, key_obj)
        if btype is list and ktype is int:
            return list.__getitem__(base_obj, key_obj)
        if btype is tuple and ktype is int:
            return tuple.__getitem__(base_obj, key_obj)
        if btype in (str, bytes) and ktype is int:
            return base_obj[key_obj]
    except Exception:
        return _MISSING
    return _MISSING


def _is_pure_c_hashable(obj: Any) -> bool:
    otype = type(obj)
    if otype in _SAFE_PRIMITIVE_TYPES:
        return True
    if otype is tuple:
        return all(_is_pure_c_hashable(item) for item in obj)
    return False


def _is_synthetic_pytest_var(name: Any) -> bool:
    return isinstance(name, str) and (
        name.startswith("@py_assert")
        or name.startswith("@py_format")
        or name == "@pytest_ar"
    )


def _is_skipped_global(name: Any, f_globals: dict[str, Any]) -> bool:
    if not isinstance(name, str) or name.startswith("@"):
        return True
    if name not in f_globals:
        return True
    val = f_globals[name]
    if isinstance(val, _SKIP_GLOBAL_TYPES):
        return True
    if getattr(builtins, name, _MISSING) is val:
        return True
    return False


def _extract_referenced_locals(ins: DecodedInstruction) -> list[tuple[str, str]]:
    """Return list of (op_kind, var_name) for local var accesses in ins."""
    opname = ins.opname
    argval = ins.argval
    out: list[tuple[str, str]] = []
    if opname in _LOAD_FAST_SINGLE_OPS and isinstance(argval, str):
        out.append(("LOAD", argval))
    elif opname in _LOAD_FAST_PAIR_OPS and isinstance(argval, tuple) and len(argval) == 2:
        if isinstance(argval[0], str):
            out.append(("LOAD", argval[0]))
        if isinstance(argval[1], str):
            out.append(("LOAD", argval[1]))
    elif opname in ("STORE_FAST", "STORE_NAME") and isinstance(argval, str):
        out.append(("STORE", argval))
    elif opname == "STORE_FAST_LOAD_FAST" and isinstance(argval, tuple) and len(argval) == 2:
        if isinstance(argval[0], str):
            out.append(("STORE", argval[0]))
        if isinstance(argval[1], str):
            out.append(("LOAD", argval[1]))
    elif opname == "STORE_FAST_STORE_FAST" and isinstance(argval, tuple) and len(argval) == 2:
        if isinstance(argval[0], str):
            out.append(("STORE", argval[0]))
        if isinstance(argval[1], str):
            out.append(("STORE", argval[1]))
    elif opname in ("DELETE_FAST", "DELETE_NAME") and isinstance(argval, str):
        out.append(("DELETE", argval))
    elif opname == "LOAD_NAME" and isinstance(argval, str):
        out.append(("LOAD", argval))
    return out


def _collect_py_assert_flow(
    instrs: Sequence[DecodedInstruction],
    lasti: int,
) -> dict[str, set[str]]:
    """Map each `@py_assert*` variable to the set of `@py_assert*` inputs flowing into it."""
    deps: dict[str, set[str]] = {}
    stack: list[set[str]] = []
    block_stacks: dict[int, list[set[str]]] = {}
    reachable = True

    for ins in instrs:
        if ins.offset > lasti:
            break
        offset = ins.offset
        if offset in block_stacks:
            saved = block_stacks[offset]
            if not reachable:
                stack = [set(s) for s in saved]
                reachable = True
            elif len(stack) == len(saved):
                stack = [a | b for a, b in zip(stack, saved)]
        elif not reachable:
            stack = []
            reachable = True

        opname = ins.opname
        arg = ins.arg
        argval = ins.argval
        has_jump = ins.opcode in _HAS_JUMP
        fall_eff = _safe_stack_effect(ins.opcode, arg, jump=False if has_jump else None)
        jump_eff = _safe_stack_effect(ins.opcode, arg, jump=True) if has_jump else fall_eff

        if has_jump and isinstance(argval, int) and argval > offset:
            j_stk = [set(s) for s in stack]
            _apply_set_effect(j_stk, jump_eff, opname)
            if argval not in block_stacks:
                block_stacks[argval] = j_stk

        if opname in _LOAD_FAST_SINGLE_OPS or opname == "LOAD_NAME":
            s = {argval} if isinstance(argval, str) and argval.startswith("@py_assert") else set()
            stack.append(s)
        elif opname in _LOAD_FAST_PAIR_OPS and isinstance(argval, tuple) and len(argval) == 2:
            for item in argval:
                s = {item} if isinstance(item, str) and item.startswith("@py_assert") else set()
                stack.append(s)
        elif opname in ("STORE_FAST", "STORE_NAME"):
            rhs = stack.pop() if stack else set()
            if isinstance(argval, str) and argval.startswith("@py_assert"):
                deps.setdefault(argval, set()).update(rhs)
        elif opname == "STORE_FAST_LOAD_FAST" and isinstance(argval, tuple) and len(argval) == 2:
            rhs = stack.pop() if stack else set()
            a, b = argval
            if isinstance(a, str) and a.startswith("@py_assert"):
                deps.setdefault(a, set()).update(rhs)
            sb = {b} if isinstance(b, str) and b.startswith("@py_assert") else set()
            stack.append(sb)
        elif opname == "STORE_FAST_STORE_FAST" and isinstance(argval, tuple) and len(argval) == 2:
            rhs1 = stack.pop() if stack else set()
            rhs2 = stack.pop() if stack else set()
            a, b = argval
            if isinstance(a, str) and a.startswith("@py_assert"):
                deps.setdefault(a, set()).update(rhs1)
            if isinstance(b, str) and b.startswith("@py_assert"):
                deps.setdefault(b, set()).update(rhs2)
        elif opname == "COPY":
            idx = int(arg or 1)
            item = set(stack[-idx]) if 1 <= idx <= len(stack) else set()
            stack.append(item)
        elif opname == "DUP_TOP":
            stack.append(set(stack[-1]) if stack else set())
        elif opname == "SWAP":
            idx = int(arg or 1)
            if 2 <= idx <= len(stack):
                stack[-1], stack[-idx] = stack[-idx], stack[-1]
        elif opname == "ROT_TWO" and len(stack) >= 2:
            stack[-1], stack[-2] = stack[-2], stack[-1]
        elif opname == "ROT_THREE" and len(stack) >= 3:
            stack[-3:] = [stack[-1], stack[-3], stack[-2]]
        else:
            _apply_set_effect(stack, fall_eff, opname)

        if opname in ("JUMP_FORWARD", "JUMP_ABSOLUTE", "JUMP_BACKWARD", "JUMP_BACKWARD_NO_INTERRUPT", "RETURN_VALUE", "RETURN_CONST", "RAISE_VARARGS", "RERAISE"):
            reachable = False

    # Transitive closure
    closure: dict[str, set[str]] = {}
    for var in deps:
        seen: set[str] = set()
        work = list(deps.get(var, ()))
        while work:
            nxt = work.pop()
            if nxt not in seen:
                seen.add(nxt)
                work.extend(deps.get(nxt, ()))
        closure[var] = seen
    return closure


def _apply_set_effect(stk: list[set[str]], eff: int, opname: str) -> None:
    if eff <= 0:
        pops = -eff
        if opname not in ("POP_TOP", "POP_JUMP_IF_FALSE", "POP_JUMP_IF_TRUE", "POP_JUMP_FORWARD_IF_FALSE", "POP_JUMP_FORWARD_IF_TRUE", "POP_JUMP_BACKWARD_IF_FALSE", "POP_JUMP_BACKWARD_IF_TRUE", "POP_JUMP_IF_NONE", "POP_JUMP_IF_NOT_NONE", "STORE_ATTR", "STORE_SUBSCR", "STORE_GLOBAL", "STORE_DEREF", "DELETE_ATTR", "DELETE_SUBSCR"):
            # Preserve merged dependency union on combined operations
            merged: set[str] = set()
            for _ in range(pops + 1):
                if stk:
                    merged |= stk.pop()
            stk.append(merged)
            return
        for _ in range(pops):
            if stk:
                stk.pop()
    else:
        for _ in range(eff):
            stk.append(set())


def prune_pytest_assert_locals(
    frame: types.FrameType,
    instrs: Sequence[DecodedInstruction],
    lasti: int,
) -> tuple[set[str], list[str]]:
    """Identify active vs pruned (short-circuited or already-passing) @py_assert* locals."""
    try:
        f_locals = frame.f_locals
    except Exception:
        return (set(), [])

    live_py_vars: dict[str, Any] = {
        k: v
        for k, v in f_locals.items()
        if isinstance(k, str) and k.startswith("@py_assert")
    }

    ordered_names: list[str] = []
    seen_names: set[str] = set()
    last_op_for_var: dict[str, str] = {}

    for ins in instrs:
        for op_kind, var_name in _extract_referenced_locals(ins):
            if not var_name.startswith("@py_assert"):
                continue
            if ins.offset <= lasti:
                last_op_for_var[var_name] = op_kind
            if var_name not in seen_names:
                seen_names.add(var_name)
                ordered_names.append(var_name)

    for vname in getattr(frame.f_code, "co_varnames", ()):
        if isinstance(vname, str) and vname.startswith("@py_assert") and vname not in seen_names:
            seen_names.add(vname)
            ordered_names.append(vname)

    for k in live_py_vars:
        if k not in seen_names:
            seen_names.add(k)
            ordered_names.append(k)

    if not ordered_names:
        return (set(), [])

    pruned: list[str] = []
    pruned_set: set[str] = set()
    live_ordered: list[tuple[str, Any]] = []

    for name in ordered_names:
        if name not in live_py_vars:
            # Skip vars deleted by earlier completed assertions unless never deleted
            if last_op_for_var.get(name) != "DELETE":
                pruned.append(name)
                pruned_set.add(name)
        else:
            live_ordered.append((name, live_py_vars[name]))

    # Check for compound `and` assertion where earlier conjunct(s) evaluated to `True`
    # while a later conjunct evaluated to `False`.
    false_indices = [idx for idx, (_, val) in enumerate(live_ordered) if val is False]
    if false_indices:
        flow_closure = _collect_py_assert_flow(instrs, lasti)
        last_false_idx = false_indices[-1]
        failing_names = {live_ordered[idx][0] for idx in false_indices}

        # Prune earlier `val is True` conjuncts that do NOT flow into any failing var.
        for idx in range(last_false_idx):
            name, val = live_ordered[idx]
            if val is True and not any(
                name in flow_closure.get(fail_name, ()) for fail_name in failing_names
            ):
                if name not in pruned_set:
                    pruned.append(name)
                    pruned_set.add(name)

        # Also transitively prune earlier @py_assert* vars that ONLY feed pruned vars
        # and never feed any remaining active var.
        changed = True
        while changed:
            changed = False
            active_candidates = [n for n, _ in live_ordered if n not in pruned_set]
            for name, _ in live_ordered:
                if name in pruned_set:
                    continue
                feeds_pruned = any(
                    name in flow_closure.get(p, ()) for p in pruned_set
                )
                feeds_active = any(
                    name in flow_closure.get(a, ()) for a in active_candidates if a != name
                )
                if feeds_pruned and not feeds_active:
                    pruned.append(name)
                    pruned_set.add(name)
                    changed = True

    active = {name for name, _ in live_ordered if name not in pruned_set}
    return (active, pruned)


def _apply_stack_effect(stk: list[Any], eff: int, opname: str, offset: int) -> None:
    if opname in (
        "POP_TOP",
        "POP_JUMP_IF_FALSE",
        "POP_JUMP_IF_TRUE",
        "POP_JUMP_FORWARD_IF_FALSE",
        "POP_JUMP_FORWARD_IF_TRUE",
        "POP_JUMP_BACKWARD_IF_FALSE",
        "POP_JUMP_BACKWARD_IF_TRUE",
        "POP_JUMP_IF_NONE",
        "POP_JUMP_IF_NOT_NONE",
        "POP_JUMP_FORWARD_IF_NONE",
        "POP_JUMP_FORWARD_IF_NOT_NONE",
        "POP_JUMP_BACKWARD_IF_NONE",
        "POP_JUMP_BACKWARD_IF_NOT_NONE",
        "STORE_ATTR",
        "STORE_SUBSCR",
        "STORE_GLOBAL",
        "STORE_DEREF",
        "DELETE_ATTR",
        "DELETE_SUBSCR",
        "RAISE_VARARGS",
        "RETURN_VALUE",
        "END_SEND",
    ):
        if eff < 0:
            for _ in range(-eff):
                if stk:
                    stk.pop()
        return

    if eff <= 1:
        pops = max(0, 1 - eff)
        children: list[Any] = []
        for _ in range(pops):
            if stk:
                children.append(stk.pop())
        children.reverse()
        filtered = tuple(c for c in children if c != _NODE_NULL)
        if filtered:
            stk.append(("op", opname, filtered, offset))
        else:
            stk.append(_NODE_UNKNOWN)
    elif eff > 1:
        for _ in range(eff):
            stk.append(_NODE_UNKNOWN)


def _expr_name(node: Any) -> str:
    if not isinstance(node, tuple) or not node:
        return "<expr>"
    tag = node[0]
    if tag == "local":
        return str(node[1])
    if tag == "local_use":
        return str(node[1])
    if tag == "global":
        return f"global:{node[1]}"
    if tag == "deref":
        return f"cell:{node[1]}"
    if tag == "const":
        return repr(node[1])
    if tag == "attr":
        return f"{_expr_name(node[1])}.{node[2]}"
    if tag == "subscr":
        return f"{_expr_name(node[1])}[{_expr_name(node[2])}]"
    if tag == "contains":
        return f"{_expr_name(node[2])} in {_expr_name(node[1])}"
    if tag == "op":
        if node[1] in ("CALL", "CALL_KW", "CALL_FUNCTION", "CALL_FUNCTION_KW", "CALL_FUNCTION_EX") and node[2]:
            return f"{_expr_name(node[2][0])}(...)"
        return "<expr>"
    return "<expr>"


def _eval_node_safe(node: Any, frame: types.FrameType, depth: int = 0) -> Any:
    if depth > 8 or not isinstance(node, tuple) or not node:
        return _MISSING
    tag = node[0]
    try:
        if tag == "const":
            return node[1]
        if tag in ("local", "local_use"):
            name = node[1]
            val = frame.f_locals.get(name, _MISSING)
            if val is not _MISSING:
                return val
            if tag == "local_use" and len(node) >= 4 and node[3] is not None:
                return _eval_node_safe(node[3], frame, depth + 1)
            return _MISSING
        if tag == "global":
            name = node[1]
            if name in frame.f_globals:
                return frame.f_globals[name]
            return getattr(builtins, name, _MISSING)
        if tag == "deref":
            return frame.f_locals.get(node[1], _MISSING)
        if tag == "attr":
            base_obj = _eval_node_safe(node[1], frame, depth + 1)
            return _safe_read_attr(base_obj, node[2])
        if tag == "subscr":
            base_obj = _eval_node_safe(node[1], frame, depth + 1)
            key_obj = _eval_node_safe(node[2], frame, depth + 1)
            return _safe_read_subscr(base_obj, key_obj, is_contains=False)
        if tag == "contains":
            base_obj = _eval_node_safe(node[1], frame, depth + 1)
            key_obj = _eval_node_safe(node[2], frame, depth + 1)
            return _safe_read_subscr(base_obj, key_obj, is_contains=True)
    except Exception:
        return _MISSING
    return _MISSING


def _simulate_to_lasti(
    frame: types.FrameType,
    instrs: Sequence[DecodedInstruction],
    lasti: int,
    pruned_set: set[str],
) -> tuple[
    list[Any],
    dict[str, Any],
    dict[int, Any],
    dict[int, Any],
    DecodedInstruction | None,
]:
    """Forward abstract stack simulation up to `lasti` building a dataflow DAG."""
    stack: list[Any] = []
    block_stacks: dict[int, list[Any]] = {}
    last_var_def: dict[str, Any] = {}
    jump_conds: dict[int, Any] = {}
    instr_nodes: dict[int, Any] = {}
    ins_at_lasti: DecodedInstruction | None = None
    last_stack_before_fail: list[Any] = []
    reachable = True

    for ins in instrs:
        if ins.offset > lasti:
            break
        offset = ins.offset
        if offset in block_stacks:
            saved = block_stacks[offset]
            if not reachable:
                stack = list(saved)
                reachable = True
            elif len(stack) == len(saved):
                stack = [a if a == b else b for a, b in zip(stack, saved)]
        elif not reachable:
            stack = []
            reachable = True

        opname = ins.opname
        arg = ins.arg
        argval = ins.argval
        has_jump = ins.opcode in _HAS_JUMP
        fall_eff = _safe_stack_effect(ins.opcode, arg, jump=False if has_jump else None)
        jump_eff = _safe_stack_effect(ins.opcode, arg, jump=True) if has_jump else fall_eff

        if opname in _CONDITIONAL_JUMP_OPS and stack:
            jump_conds[offset] = stack[-1]

        if offset == lasti or offset < lasti:
            ins_at_lasti = ins
            last_stack_before_fail = list(stack)

        # Capture jump target stack state BEFORE mutating stack for fallthrough
        if has_jump and isinstance(argval, int) and argval > offset and argval not in block_stacks:
            j_stk = list(stack)
            _apply_stack_effect(j_stk, jump_eff, opname, offset)
            block_stacks[argval] = j_stk

        if opname in _LOAD_FAST_SINGLE_OPS and isinstance(argval, str):
            def_node = None if argval in pruned_set else last_var_def.get(argval)
            node = ("local_use", argval, offset, def_node)
            stack.append(node)
            instr_nodes[offset] = node
        elif opname in _LOAD_FAST_PAIR_OPS and isinstance(argval, tuple) and len(argval) == 2:
            for item in argval:
                if isinstance(item, str):
                    def_node = None if item in pruned_set else last_var_def.get(item)
                    stack.append(("local_use", item, offset, def_node))
                else:
                    stack.append(_NODE_UNKNOWN)
        elif opname in ("STORE_FAST", "STORE_NAME") and isinstance(argval, str):
            rhs = stack.pop() if stack else _NODE_UNKNOWN
            if argval not in pruned_set:
                last_var_def[argval] = rhs
        elif opname == "STORE_FAST_LOAD_FAST" and isinstance(argval, tuple) and len(argval) == 2:
            rhs = stack.pop() if stack else _NODE_UNKNOWN
            a, b = argval
            if isinstance(a, str) and a not in pruned_set:
                last_var_def[a] = rhs
            if isinstance(b, str):
                def_node = None if b in pruned_set else last_var_def.get(b)
                stack.append(("local_use", b, offset, def_node))
            else:
                stack.append(_NODE_UNKNOWN)
        elif opname == "STORE_FAST_STORE_FAST" and isinstance(argval, tuple) and len(argval) == 2:
            rhs1 = stack.pop() if stack else _NODE_UNKNOWN
            rhs2 = stack.pop() if stack else _NODE_UNKNOWN
            a, b = argval
            if isinstance(a, str) and a not in pruned_set:
                last_var_def[a] = rhs1
            if isinstance(b, str) and b not in pruned_set:
                last_var_def[b] = rhs2
        elif opname in ("LOAD_GLOBAL", "LOAD_NAME"):
            gnode = ("global", argval, offset)
            instr_nodes[offset] = gnode
            if fall_eff == 2 and sys.version_info < (3, 13):
                stack.append(_NODE_NULL)
            stack.append(gnode)
            if fall_eff == 2 and sys.version_info >= (3, 13):
                stack.append(_NODE_NULL)
        elif opname in _DEREF_LOAD_OPS:
            if opname == "LOAD_FROM_DICT_OR_DEREF" and stack:
                stack.pop()
            dnode = ("deref", argval, offset)
            instr_nodes[offset] = dnode
            stack.append(dnode)
        elif opname == "LOAD_FROM_DICT_OR_GLOBALS":
            if stack:
                stack.pop()
            gnode = ("global", argval, offset)
            instr_nodes[offset] = gnode
            stack.append(gnode)
        elif opname in ("LOAD_CONST", "LOAD_SMALL_INT"):
            cnode = _NODE_UNKNOWN if isinstance(argval, types.CodeType) else ("const", argval)
            stack.append(cnode)
        elif opname in ("LOAD_ATTR", "LOAD_METHOD"):
            base = stack.pop() if stack else _NODE_UNKNOWN
            anode = ("attr", base, argval, offset)
            instr_nodes[offset] = anode
            is_method = (opname == "LOAD_METHOD") or (
                sys.version_info >= (3, 12) and ((arg or 0) & 1) != 0
            )
            stack.append(anode)
            if is_method or fall_eff == 1:
                stack.append(_NODE_NULL)
        elif opname == "BINARY_SUBSCR" or (opname == "BINARY_OP" and arg == 26):
            key = stack.pop() if stack else _NODE_UNKNOWN
            base = stack.pop() if stack else _NODE_UNKNOWN
            snode = ("subscr", base, key, offset)
            instr_nodes[offset] = snode
            stack.append(snode)
        elif opname == "CONTAINS_OP":
            base = stack.pop() if stack else _NODE_UNKNOWN
            key = stack.pop() if stack else _NODE_UNKNOWN
            cnode = ("contains", base, key, offset)
            instr_nodes[offset] = cnode
            stack.append(cnode)
        elif opname == "UNPACK_SEQUENCE":
            seq = stack.pop() if stack else _NODE_UNKNOWN
            unode = ("op", "UNPACK_SEQUENCE", (seq,), offset)
            for _ in range(max(0, fall_eff + 1)):
                stack.append(unode)
        elif opname == "COPY":
            idx = int(arg or 1)
            stack.append(stack[-idx] if 1 <= idx <= len(stack) else _NODE_UNKNOWN)
        elif opname == "DUP_TOP":
            stack.append(stack[-1] if stack else _NODE_UNKNOWN)
        elif opname == "DUP_TOP_TWO" and len(stack) >= 2:
            stack.extend(stack[-2:])
        elif opname == "SWAP":
            idx = int(arg or 1)
            if 2 <= idx <= len(stack):
                stack[-1], stack[-idx] = stack[-idx], stack[-1]
        elif opname == "ROT_TWO" and len(stack) >= 2:
            stack[-1], stack[-2] = stack[-2], stack[-1]
        elif opname == "ROT_THREE" and len(stack) >= 3:
            stack[-3:] = [stack[-1], stack[-3], stack[-2]]
        elif opname in ("STORE_DEREF", "STORE_GLOBAL"):
            rhs = stack.pop() if stack else _NODE_UNKNOWN
            if isinstance(argval, str) and argval not in pruned_set:
                last_var_def[argval] = rhs
        else:
            _apply_stack_effect(stack, fall_eff, opname, offset)

        if offset >= lasti:
            break

        if opname in (
            "JUMP_FORWARD",
            "JUMP_ABSOLUTE",
            "JUMP_BACKWARD",
            "JUMP_BACKWARD_NO_INTERRUPT",
            "RETURN_VALUE",
            "RETURN_CONST",
            "RAISE_VARARGS",
            "RERAISE",
        ):
            reachable = False

    return (last_stack_before_fail, last_var_def, jump_conds, instr_nodes, ins_at_lasti)


def _slice_frame_backward_raw(
    frame: types.FrameType,
    lasti: int,
    *,
    project_root: str | Path | None = None,
    include_paths: Sequence[str | Path] | None = None,
) -> tuple[
    dict[str, Any],
    list[str],
    list[str],
    list[SharedReadSite],
    list[TargetOffsetSpec],
    list[dict[str, Any]],
]:
    code = frame.f_code
    norm_file = _normalize_slice_file(code.co_filename, project_root, include_paths=include_paths)
    func_name = code.co_name
    default_line = int(frame.f_lineno or code.co_firstlineno or 0)

    instrs = list(decode_co_code(code))
    exc_entries = list(decode_exception_table(code))
    line_map = _build_line_map(code, instrs, default_line)
    instr_by_offset = {ins.offset: ins for ins in instrs}

    active_handlers: list[dict[str, Any]] = []
    for entry in exc_entries:
        if entry.start <= lasti < entry.end:
            active_handlers.append(
                {
                    "start": int(entry.start),
                    "end": int(entry.end),
                    "target": int(entry.target),
                    "depth": int(getattr(entry, "depth", 0)),
                    "lasti": bool(getattr(entry, "lasti", False)),
                }
            )

    active_assert_vars, pruned_assert_vars = prune_pytest_assert_locals(frame, instrs, lasti)
    pruned_set = set(pruned_assert_vars)

    stack_at_fail, last_var_def, jump_conds, instr_nodes, ins_last = _simulate_to_lasti(
        frame, instrs, lasti, pruned_set
    )

    fail_offset = ins_last.offset if ins_last is not None else max(0, int(lasti))
    fail_line = line_map.get(fail_offset, default_line)
    failing_loc = {
        "file": norm_file,
        "line": fail_line,
        "function": func_name,
        "offset": fail_offset,
    }

    def _node_uses_pruned(root: Any) -> bool:
        if not pruned_set:
            return False
        stack_chk: list[Any] = [root]
        seen_chk: set[int] = set()
        while stack_chk:
            cur = stack_chk.pop()
            if not isinstance(cur, tuple) or not cur:
                continue
            cid = id(cur)
            if cid in seen_chk:
                continue
            seen_chk.add(cid)
            t = cur[0]
            if t in ("local", "local_use"):
                if isinstance(cur[1], str) and cur[1] in pruned_set:
                    return True
                if t == "local_use" and len(cur) >= 4 and cur[3] is not None:
                    stack_chk.append(cur[3])
            elif t == "attr":
                stack_chk.append(cur[1])
            elif t in ("subscr", "contains"):
                stack_chk.append(cur[1])
                stack_chk.append(cur[2])
            elif t == "op":
                stack_chk.extend(cur[2])
        return False

    # Choose backward slice seeds
    seeds: list[Any] = []
    if active_assert_vars:
        for name in sorted(active_assert_vars):
            if name in last_var_def and not _node_uses_pruned(last_var_def[name]):
                seeds.append(last_var_def[name])

    if not seeds and ins_last is not None:
        if ins_last.offset in instr_nodes:
            seeds.append(instr_nodes[ins_last.offset])
        if ins_last.opname in ("RAISE_VARARGS", "RERAISE", "LOAD_ASSERTION_ERROR"):
            # Find the controlling conditional branch preceding the raise/assert site
            best_jump_offset = -1
            has_load_assert_err = any(
                ins.opname == "LOAD_ASSERTION_ERROR" and ins.offset <= ins_last.offset
                for ins in instrs
            )
            for j_off in jump_conds:
                if j_off <= ins_last.offset and j_off > best_jump_offset:
                    j_ins = instr_by_offset.get(j_off)
                    if j_ins is not None and isinstance(j_ins.argval, int):
                        skips_fail_block = j_ins.argval > ins_last.offset
                        if skips_fail_block or has_load_assert_err:
                            best_jump_offset = j_off
            if best_jump_offset >= 0:
                seeds.append(jump_conds[best_jump_offset])
        if stack_at_fail:
            pops = max(
                0,
                1
                - _safe_stack_effect(
                    ins_last.opcode,
                    ins_last.arg,
                    jump=False if ins_last.opcode in _HAS_JUMP else None,
                ),
            )
            if pops > 0:
                seeds.extend(stack_at_fail[-pops:])
            elif not seeds:
                seeds.append(stack_at_fail[-1])

    root_vars: list[str] = []
    seen_vars: set[str] = set()
    shared_reads: list[SharedReadSite] = []
    seen_reads: set[tuple[str, int, int, str, str]] = set()

    read_attr_names: set[str] = set()
    read_global_names: set[str] = set()
    read_deref_names: set[str] = set()
    read_subscr_bases: set[str] = set()

    visited_nodes: set[int] = set()
    work: list[Any] = list(seeds)

    def _add_root_var(vname: str) -> None:
        if (
            vname
            and vname not in pruned_set
            and not _is_synthetic_pytest_var(vname)
            and vname not in seen_vars
        ):
            seen_vars.add(vname)
            root_vars.append(vname)

    def _add_shared_read(site: SharedReadSite) -> None:
        key = (site.file, site.line, site.offset, site.kind, site.expr)
        if key not in seen_reads:
            seen_reads.add(key)
            shared_reads.append(site)

    while work:
        node = work.pop()
        if not isinstance(node, tuple) or not node:
            continue
        nid = id(node)
        if nid in visited_nodes:
            continue
        visited_nodes.add(nid)

        tag = node[0]
        if tag in ("local", "local_use"):
            vname = node[1]
            if isinstance(vname, str):
                if vname in pruned_set:
                    continue
                _add_root_var(vname)
            if tag == "local_use" and len(node) >= 4 and node[3] is not None:
                work.append(node[3])
        elif tag == "global":
            gname = node[1]
            off = int(node[2])
            if isinstance(gname, str) and not _is_skipped_global(gname, frame.f_globals):
                _add_root_var(gname)
                read_global_names.add(gname)
                gval = frame.f_globals.get(gname, _MISSING)
                ins = instr_by_offset.get(off)
                _add_shared_read(
                    SharedReadSite(
                        file=norm_file,
                        line=line_map.get(off, default_line),
                        function=func_name,
                        offset=off,
                        opname=ins.opname if ins is not None else "LOAD_GLOBAL",
                        kind="global_read",
                        expr=f"global:{gname}",
                        obj_id=id(frame.f_globals),
                        key_hash=_safe_key_hash(gname),
                        live_value_repr=_safe_repr(gval),
                    )
                )
        elif tag == "deref":
            dname = node[1]
            off = int(node[2])
            if isinstance(dname, str) and not _is_synthetic_pytest_var(dname):
                _add_root_var(dname)
                read_deref_names.add(dname)
                dval = frame.f_locals.get(dname, _MISSING)
                ins = instr_by_offset.get(off)
                _add_shared_read(
                    SharedReadSite(
                        file=norm_file,
                        line=line_map.get(off, default_line),
                        function=func_name,
                        offset=off,
                        opname=ins.opname if ins is not None else "LOAD_DEREF",
                        kind="deref_read",
                        expr=f"cell:{dname}",
                        obj_id=id(code),
                        key_hash=_safe_key_hash(dname),
                        live_value_repr=_safe_repr(dval),
                    )
                )
        elif tag == "attr":
            base_node, attr_name, off = node[1], node[2], int(node[3])
            if isinstance(attr_name, str) and not attr_name.startswith("@"):
                # Skip internal pytest helpers like @pytest_ar._call_reprcompare
                if not (
                    isinstance(base_node, tuple)
                    and len(base_node) >= 2
                    and base_node[1] == "@pytest_ar"
                ):
                    read_attr_names.add(attr_name)
                    base_obj = _eval_node_safe(base_node, frame)
                    attr_val = _safe_read_attr(base_obj, attr_name)
                    ins = instr_by_offset.get(off)
                    _add_shared_read(
                        SharedReadSite(
                            file=norm_file,
                            line=line_map.get(off, default_line),
                            function=func_name,
                            offset=off,
                            opname=ins.opname if ins is not None else "LOAD_ATTR",
                            kind="attr_read",
                            expr=f"{_expr_name(base_node)}.{attr_name}",
                            obj_id=id(base_obj) if base_obj is not _MISSING else None,
                            key_hash=_safe_key_hash(attr_name),
                            live_value_repr=_safe_repr(attr_val),
                        )
                    )
            work.append(base_node)
        elif tag in ("subscr", "contains"):
            base_node, key_node, off = node[1], node[2], int(node[3])
            base_label = _expr_name(base_node)
            if base_label and base_label != "<expr>":
                read_subscr_bases.add(base_label)
            base_obj = _eval_node_safe(base_node, frame)
            key_obj = _eval_node_safe(key_node, frame)
            is_contains = tag == "contains"
            val = _safe_read_subscr(base_obj, key_obj, is_contains=is_contains)
            ins = instr_by_offset.get(off)
            expr_str = (
                f"{_expr_name(key_node)} in {base_label}"
                if is_contains
                else f"{base_label}[{_expr_name(key_node)}]"
            )
            _add_shared_read(
                SharedReadSite(
                    file=norm_file,
                    line=line_map.get(off, default_line),
                    function=func_name,
                    offset=off,
                    opname=ins.opname if ins is not None else "BINARY_SUBSCR",
                    kind="subscr_read",
                    expr=expr_str,
                    obj_id=id(base_obj) if base_obj is not _MISSING else None,
                    key_hash=_safe_key_hash(key_obj),
                    live_value_repr=_safe_repr(val),
                )
            )
            work.append(base_node)
            work.append(key_node)
        elif tag == "op":
            for child in node[2]:
                work.append(child)

    # Order shared reads by bytecode offset ascending for deterministic reporting
    shared_reads.sort(key=lambda r: r.offset)

    target_offsets: list[TargetOffsetSpec] = [
        TargetOffsetSpec(
            file=norm_file,
            function=func_name,
            line=fail_line,
            offset=fail_offset,
            role="assert_site",
        )
    ]
    for sr in shared_reads:
        target_offsets.append(
            TargetOffsetSpec(
                file=sr.file,
                function=sr.function,
                line=sr.line,
                offset=sr.offset,
                role="window_open",
            )
        )

    # Scan full code object for matching write offsets (`conflict_write`)
    for ins in instrs:
        opname = ins.opname
        argval = ins.argval
        is_conflict = False
        if opname in ("STORE_ATTR", "DELETE_ATTR") and argval in read_attr_names:
            is_conflict = True
        elif opname in ("STORE_GLOBAL", "DELETE_GLOBAL", "STORE_NAME", "DELETE_NAME") and argval in read_global_names:
            is_conflict = True
        elif opname in ("STORE_DEREF", "DELETE_DEREF") and argval in read_deref_names:
            is_conflict = True
        elif opname in ("STORE_SUBSCR", "DELETE_SUBSCR") and read_subscr_bases:
            is_conflict = True
        if is_conflict:
            target_offsets.append(
                TargetOffsetSpec(
                    file=norm_file,
                    function=func_name,
                    line=line_map.get(ins.offset, default_line),
                    offset=ins.offset,
                    role="conflict_write",
                )
            )

    return (
        failing_loc,
        root_vars,
        pruned_assert_vars,
        shared_reads,
        target_offsets,
        active_handlers,
    )


def slice_frame_backward(
    frame: types.FrameType,
    lasti: int,
    *,
    project_root: str | Path | None = None,
    include_paths: Sequence[str | Path] | None = None,
) -> dict[str, Any]:
    """Slice a single live frame backward from `lasti` into structured crash context."""
    try:
        (
            failing_loc,
            root_vars,
            pruned_assert_vars,
            shared_reads,
            target_offsets,
            exception_handlers,
        ) = _slice_frame_backward_raw(
            frame,
            lasti,
            project_root=project_root,
            include_paths=include_paths,
        )
        return {
            "failing_loc": failing_loc,
            "root_vars": root_vars,
            "pruned_assert_vars": pruned_assert_vars,
            "shared_reads": [r.to_dict() for r in shared_reads],
            "target_offsets": [t.to_dict() for t in target_offsets],
            "exception_handlers": exception_handlers,
        }
    except Exception:
        code = frame.f_code
        return {
            "failing_loc": {
                "file": _normalize_slice_file(
                    code.co_filename, project_root, include_paths=include_paths
                ),
                "line": int(frame.f_lineno or code.co_firstlineno or 0),
                "function": code.co_name,
                "offset": max(0, int(lasti)),
            },
            "root_vars": [],
            "pruned_assert_vars": [],
            "shared_reads": [],
            "target_offsets": [],
            "exception_handlers": [],
        }


def _is_under_dir(path_str: str, base_dir: str) -> bool:
    return path_str == base_dir or path_str.startswith(base_dir + os.sep)


def _normalize_slice_file(
    filename: str | None,
    project_root: str | Path | None = None,
    *,
    include_paths: Sequence[str | Path] | None = None,
) -> str:
    """Normalize a slice file path relative to project_root/include_paths with zero sandbox paths."""
    if not filename:
        return ""
    if filename.startswith("<") and filename.endswith(">"):
        return filename

    if project_root is not None:
        if not os.path.isabs(filename) and not filename.startswith(".."):
            return filename.replace("\\", "/")
        cand_path = (
            os.path.normpath(os.path.join(os.path.abspath(os.fspath(project_root)), filename))
            if filename.startswith("..") and not os.path.isabs(filename)
            else filename
        )
        abs_file = os.path.abspath(cand_path)
        real_file = os.path.realpath(cand_path)
        root_str = os.fspath(project_root)
        for f_cand, r_cand in (
            (real_file, os.path.realpath(root_str)),
            (abs_file, os.path.abspath(root_str)),
        ):
            if _is_under_dir(f_cand, r_cand):
                return os.path.relpath(f_cand, r_cand).replace(os.sep, "/")
        if include_paths:
            for inc in include_paths:
                inc_str = os.fspath(inc)
                for f_cand, inc_raw in (
                    (real_file, os.path.realpath(inc_str)),
                    (abs_file, os.path.abspath(inc_str)),
                ):
                    if _is_under_dir(f_cand, inc_raw):
                        base_dir = os.path.dirname(inc_raw) if f_cand == inc_raw else inc_raw
                        return os.path.relpath(f_cand, base_dir).replace(os.sep, "/")
        return os.path.basename(abs_file)

    if include_paths:
        abs_file = os.path.abspath(filename)
        real_file = os.path.realpath(filename)
        for inc in include_paths:
            inc_str = os.fspath(inc)
            for f_cand, inc_raw in (
                (real_file, os.path.realpath(inc_str)),
                (abs_file, os.path.abspath(inc_str)),
            ):
                if _is_under_dir(f_cand, inc_raw):
                    base_dir = os.path.dirname(inc_raw) if f_cand == inc_raw else inc_raw
                    return os.path.relpath(f_cand, base_dir).replace(os.sep, "/")

    return normalize_loc(filename, None, None)


def _is_internal_frame(
    frame: types.FrameType,
    *,
    project_root: str | Path | None = None,
    include_paths: Sequence[str | Path] | None = None,
) -> bool:
    try:
        f_globals = getattr(frame, "f_globals", None)
        mod_name = f_globals.get("__name__") if isinstance(f_globals, dict) else None
        if isinstance(mod_name, str) and (mod_name == "rewindpy" or mod_name.startswith("rewindpy.")):
            return True

        filename = frame.f_code.co_filename or ""
        if not filename:
            return True
        if filename.startswith("<") and filename.endswith(">"):
            if filename.startswith("<frozen "):
                return True
            return bool(project_root is not None or include_paths)

        abs_fn = os.path.abspath(filename)
        real_fn = os.path.realpath(filename)
        for d in (_REWINDPY_DIR, _REWINDPY_REAL_DIR):
            if _is_under_dir(abs_fn, d) or _is_under_dir(real_fn, d):
                return True
        for sdir in _STDLIB_DIRS:
            if _is_under_dir(abs_fn, sdir) or _is_under_dir(real_fn, sdir):
                return True
        if any(marker in _IGNORED_PATH_MARKERS for marker in abs_fn.split(os.sep)) or any(
            marker in _IGNORED_PATH_MARKERS for marker in real_fn.split(os.sep)
        ):
            return True

        if project_root is not None or include_paths:
            roots: list[str] = []
            if project_root is not None:
                p_str = os.fspath(project_root)
                roots.extend((os.path.abspath(p_str), os.path.realpath(p_str)))
            if include_paths:
                for inc in include_paths:
                    i_str = os.fspath(inc)
                    roots.extend((os.path.abspath(i_str), os.path.realpath(i_str)))
            if not any(_is_under_dir(abs_fn, r) or _is_under_dir(real_fn, r) for r in roots):
                return True
        return False
    except Exception:
        return False


def _mem_event_to_writer(ev: Any) -> RecentWriterSite:
    if isinstance(ev, RecentWriterSite):
        return ev
    if isinstance(ev, dict):
        return RecentWriterSite(
            tid=int(ev.get("tid", 0)),
            step=int(ev.get("step", 0)),
            code_id_low=int(ev.get("code_id_low", 0)),
            offset=int(ev.get("offset", 0)),
            kind=int(ev.get("kind", 0)),
            obj_id=int(ev.get("obj_id", 0)),
            key_hash=int(ev.get("key_hash", 0)),
            label=str(ev.get("label", "")),
            loc=str(ev.get("loc", "")),
        )
    return RecentWriterSite(
        tid=int(getattr(ev, "tid", 0)),
        step=int(getattr(ev, "step", 0)),
        code_id_low=int(getattr(ev, "code_id_low", 0)),
        offset=int(getattr(ev, "offset", 0)),
        kind=int(getattr(ev, "kind", 0)),
        obj_id=int(getattr(ev, "obj_id", 0)),
        key_hash=int(getattr(ev, "key_hash", 0)),
        label=str(getattr(ev, "label", "")),
        loc=str(getattr(ev, "loc", "")),
    )


def _parse_loc(loc: str) -> tuple[str, int]:
    if not loc:
        return ("", 0)
    if ":" in loc:
        file_part, _, line_part = loc.rpartition(":")
        try:
            return (file_part, int(line_part))
        except ValueError:
            return (loc, 0)
    return (loc, 0)


def slice_live_traceback(
    exc: BaseException,
    tb: types.TracebackType | None = None,
    *,
    ring_buffer: NativeRingBuffer | None = None,
    project_root: str | Path | None = None,
    include_paths: Sequence[str | Path] | None = None,
    max_frames: int = 8,
) -> PythonCrashSlice | None:
    """Walk a live traceback before unwinding and join shared reads against ring_buffer."""
    try:
        active_tb = tb if tb is not None else getattr(exc, "__traceback__", None)
        if active_tb is None:
            return None

        frames_outermost_first: list[tuple[types.FrameType, int]] = []
        cur = active_tb
        while cur is not None:
            frames_outermost_first.append((cur.tb_frame, int(cur.tb_lasti)))
            cur = cur.tb_next

        if not frames_outermost_first:
            return None

        frames_innermost_first = list(reversed(frames_outermost_first))
        user_frames = [
            (f, lasti)
            for f, lasti in frames_innermost_first
            if not _is_internal_frame(f, project_root=project_root, include_paths=include_paths)
        ]
        if not user_frames:
            return None
        selected = user_frames
        if max_frames > 0:
            selected = selected[:max_frames]
        else:
            selected = selected[:1]

        primary_failing_loc: dict[str, Any] | None = None
        merged_root_vars: list[str] = []
        seen_root_vars: set[str] = set()
        merged_pruned: list[str] = []
        seen_pruned: set[str] = set()
        merged_reads: list[SharedReadSite] = []
        seen_reads: set[tuple[str, int, int, str, str]] = set()
        merged_targets: list[TargetOffsetSpec] = []
        seen_targets: set[tuple[str, str, int, int, str]] = set()
        merged_handlers: list[dict[str, Any]] = []

        def _add_target(spec: TargetOffsetSpec) -> None:
            tkey = (spec.file, spec.function, spec.line, spec.offset, spec.role)
            if tkey not in seen_targets:
                seen_targets.add(tkey)
                merged_targets.append(spec)

        for frame, lasti in selected:
            try:
                (
                    failing_loc,
                    root_vars,
                    pruned_vars,
                    reads,
                    targets,
                    handlers,
                ) = _slice_frame_backward_raw(
                    frame,
                    lasti,
                    project_root=project_root,
                    include_paths=include_paths,
                )
            except Exception:
                continue

            if primary_failing_loc is None:
                primary_failing_loc = failing_loc
            for rv in root_vars:
                if rv not in seen_root_vars:
                    seen_root_vars.add(rv)
                    merged_root_vars.append(rv)
            for pv in pruned_vars:
                if pv not in seen_pruned:
                    seen_pruned.add(pv)
                    merged_pruned.append(pv)
            for rd in reads:
                rkey = (rd.file, rd.line, rd.offset, rd.kind, rd.expr)
                if rkey not in seen_reads:
                    seen_reads.add(rkey)
                    merged_reads.append(rd)
            for tgt in targets:
                _add_target(tgt)
            merged_handlers.extend(handlers)

        if primary_failing_loc is None:
            f0, l0 = selected[0]
            primary_failing_loc = {
                "file": _normalize_slice_file(
                    f0.f_code.co_filename, project_root, include_paths=include_paths
                ),
                "line": int(f0.f_lineno or f0.f_code.co_firstlineno or 0),
                "function": f0.f_code.co_name,
                "offset": max(0, l0),
            }
            _add_target(
                TargetOffsetSpec(
                    file=primary_failing_loc["file"],
                    function=primary_failing_loc["function"],
                    line=primary_failing_loc["line"],
                    offset=primary_failing_loc["offset"],
                    role="assert_site",
                )
            )

        # Join shared reads against NativeRingBuffer
        recent_writers: list[RecentWriterSite] = []
        seen_writers: set[tuple[int, int, int, int, int, int]] = set()
        ring = ring_buffer
        if ring is None:
            try:
                ring = get_default_ring()
            except Exception:
                ring = None

        if ring is not None:
            for rd in merged_reads:
                if rd.obj_id is None:
                    continue
                try:
                    events = ring.recent_writers_for(rd.obj_id, rd.key_hash)
                    if not events and rd.key_hash is not None:
                        events = ring.recent_writers_for(rd.obj_id, None)
                except Exception:
                    events = ()
                for ev in events or ():
                    w = _mem_event_to_writer(ev)
                    wkey = (w.tid, w.step, w.code_id_low, w.offset, w.obj_id, w.key_hash)
                    if wkey not in seen_writers:
                        seen_writers.add(wkey)
                        w_file, w_line = _parse_loc(w.loc)
                        if w_file:
                            w_file = _normalize_slice_file(
                                w_file, project_root, include_paths=include_paths
                            )
                            w.loc = f"{w_file}:{w_line}" if w_line > 0 else w_file
                        recent_writers.append(w)
                        if w_file or w.offset >= 0:
                            _add_target(
                                TargetOffsetSpec(
                                    file=w_file or primary_failing_loc["file"],
                                    function="",
                                    line=w_line,
                                    offset=w.offset,
                                    role="conflict_write",
                                )
                            )

        try:
            exc_msg = str(exc)
        except Exception:
            try:
                exc_msg = object.__repr__(exc)
            except Exception:
                exc_msg = ""

        return PythonCrashSlice(
            failing_loc=primary_failing_loc,
            exception_type=type(exc).__name__,
            exception_message=exc_msg,
            root_vars=merged_root_vars,
            pruned_assert_vars=merged_pruned,
            shared_reads=merged_reads,
            recent_writers=recent_writers,
            target_offsets=merged_targets,
            exception_handlers=merged_handlers,
        )
    except Exception:
        return None
