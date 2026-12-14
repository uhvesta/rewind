"""PEP 669 sys.monitoring and sys.settrace preemption and unmanaged-thread detection."""

from __future__ import annotations

import collections
import ctypes
import dis
import inspect
import os
import platform
import sys
import sysconfig
import threading
import types
import weakref
from pathlib import Path
from typing import Any

from . import _orig
from .bytecode_engine import (
    ACTION_DISABLE,
    ACTION_MEM_TRACE,
    ACTION_RMW_COMMIT,
    ACTION_SHARED_PREEMPT,
    CodeActionBitmap,
    build_action_bitmap,
)
from .native_bridge import (
    FLAG_RMW,
    FLAG_WRITE,
    KIND_ATTR_READ,
    KIND_ATTR_WRITE,
    KIND_DEREF_READ,
    KIND_DEREF_WRITE,
    KIND_GLOBAL_READ,
    KIND_GLOBAL_WRITE,
    KIND_SUBSCR_READ,
    KIND_SUBSCR_WRITE,
    CodeActionTable,
    NativeRingBuffer,
    _IdentityWeakCache,
    _IdentityWeakSet,
    stable_key_hash,
)
from .protocol import normalize_loc, normalize_preempt_on
from .scheduler import (
    _CANONICAL_MISSING,
    _INTERNAL_OS_IDENTS,
    RewindAbortError,
    RewindScheduler,
    canonicalize_safe_race_key,
    is_safe_dict_for_lookup,
    is_safe_race_key_primitive,
    normalize_subscript_key,
    resolve_nonprimitive_race_key,
)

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
        "FOR_ITER",
        "LIST_EXTEND",
        "SET_UPDATE",
        "DICT_UPDATE",
        "DICT_MERGE",
        "LOAD_NAME",
        "STORE_NAME",
        "DELETE_NAME",
        "YIELD_VALUE",
        "SEND",
        "LOAD_SPECIAL",
        "CONTAINS_OP",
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
    return is_safe_race_key_primitive(val)


_PURE_GETTER_ALLOWED_OPS = frozenset(
    {
        "RESUME",
        "CACHE",
        "NOP",
        "COPY_FREE_VARS",
        "LOAD_FAST",
        "LOAD_FAST_BORROW",
        "LOAD_FAST_CHECK",
        "LOAD_ATTR",
        "LOAD_DEREF",
        "LOAD_GLOBAL",
        "LOAD_CONST",
        "RETURN_CONST",
        "RETURN_VALUE",
    }
)
_PURE_GETTER_NOP_OPS = frozenset({"RESUME", "CACHE", "NOP", "COPY_FREE_VARS"})
_PURE_GETTER_FAST_OPS = frozenset({"LOAD_FAST", "LOAD_FAST_BORROW", "LOAD_FAST_CHECK"})
_PURE_GETTER_CACHE: _IdentityWeakCache[types.CodeType, bool] = _IdentityWeakCache()
_PURE_GETTER_PLAN_CACHE: _IdentityWeakCache[types.CodeType, tuple[bool, bool, str | None]] = (
    _IdentityWeakCache()
)


def _analyze_pure_property_getter(fget: Any) -> tuple[bool, bool, str | None]:
    code = getattr(fget, "__code__", None)
    if not isinstance(code, types.CodeType):
        return (False, False, None)
    cached = _PURE_GETTER_PLAN_CACHE.get(code)
    if cached is not None:
        return cached
    try:
        pure = True
        has_load_attr = False
        meaningful: list[dis.Instruction] = []
        count = 0
        for instr in dis.get_instructions(code):
            count += 1
            if count > 16 or instr.opname not in _PURE_GETTER_ALLOWED_OPS:
                pure = False
                break
            if instr.opname == "LOAD_ATTR":
                has_load_attr = True
            if instr.opname not in _PURE_GETTER_NOP_OPS:
                meaningful.append(instr)
        single_self_attr: str | None = None
        if pure and has_load_attr and len(meaningful) == 3:
            ins0, ins1, ins2 = meaningful
            if (
                ins0.opname in _PURE_GETTER_FAST_OPS
                and ins0.arg == 0
                and code.co_argcount >= 1
                and ins1.opname == "LOAD_ATTR"
                and isinstance(ins1.argval, str)
                and (sys.version_info < (3, 12) or ((ins1.arg or 0) & 1) == 0)
                and ins2.opname == "RETURN_VALUE"
            ):
                single_self_attr = ins1.argval
        plan = (pure, has_load_attr, single_self_attr)
        _PURE_GETTER_PLAN_CACHE[code] = plan
        _PURE_GETTER_CACHE[code] = pure
        return plan
    except Exception:
        return (False, False, None)


def _is_pure_property_getter(fget: Any) -> bool:
    code = getattr(fget, "__code__", None)
    if not isinstance(code, types.CodeType):
        return False
    cached = _PURE_GETTER_CACHE.get(code)
    if cached is not None:
        return cached
    pure, _, _ = _analyze_pure_property_getter(fget)
    return pure


_TYPE_DICT_DESCRIPTOR = type.__dict__["__dict__"]
_TYPE_MRO_DESCRIPTOR = type.__dict__["__mro__"]
_SIMPLENAMESPACE_DICT_DESCRIPTOR = types.SimpleNamespace.__dict__["__dict__"]


def _static_class_attr(cls: type, attr_name: str, default: Any = _MISSING) -> Any:
    """Look up attr_name on cls.__mro__ without invoking __getattribute__ or descriptors."""
    try:
        mro = _TYPE_MRO_DESCRIPTOR.__get__(cls, type)
        for base in mro:
            ns = _TYPE_DICT_DESCRIPTOR.__get__(base, type)
            if attr_name in ns:
                return ns[attr_name]
    except Exception:
        pass
    return default


def _static_lookup_type_attr(obj: Any, attr_name: str, default: Any = _MISSING) -> Any:
    """Look up attr_name statically via type(obj) (never touching obj.__class__)."""
    obj_type = type(obj)
    if issubclass(obj_type, type):
        val = _static_class_attr(obj, attr_name, _MISSING)
        if val is not _MISSING:
            return val
    return _static_class_attr(obj_type, attr_name, default)


def _is_standard_instance_dict_descriptor(desc: Any, obj_type: type) -> bool:
    """Return True iff desc is CPython's built-in instance __dict__ descriptor for obj_type."""
    if desc is _SIMPLENAMESPACE_DICT_DESCRIPTOR:
        return issubclass(obj_type, types.SimpleNamespace)
    if (
        type(desc) is types.GetSetDescriptorType
        and type(desc).__name__ == "getset_descriptor"
        and getattr(desc, "__name__", None) == "__dict__"
    ):
        objclass = getattr(desc, "__objclass__", None)
        return isinstance(objclass, type) and issubclass(obj_type, objclass)
    return False


def _get_passive_instance_dict(obj: Any) -> Any:
    """Return obj's instance __dict__ passively, None if absent, or _MISSING if custom."""
    obj_type = type(obj)
    dict_desc = _static_class_attr(obj_type, "__dict__", _MISSING)
    if dict_desc is _MISSING:
        return None
    if not _is_standard_instance_dict_descriptor(dict_desc, obj_type):
        return _MISSING
    try:
        return dict_desc.__get__(obj, obj_type)
    except Exception:
        return None


def _eval_passive_attr(base_val: Any, attr_name: str) -> Any:
    """Resolve an attribute on base_val passively without running descriptors or __getattribute__."""
    static_val = _static_lookup_type_attr(base_val, attr_name, _MISSING)
    if type(static_val) is types.MemberDescriptorType:
        try:
            return static_val.__get__(base_val, type(base_val))
        except Exception:
            return _MISSING
    if (
        static_val is not _MISSING
        and _static_class_attr(type(static_val), "__get__", _MISSING) is not _MISSING
    ):
        return _MISSING
    inst_dict = _get_passive_instance_dict(base_val)
    if inst_dict is _MISSING:
        return _MISSING
    if (
        type(inst_dict) is dict
        and is_safe_dict_for_lookup(inst_dict)
        and attr_name in inst_dict
    ):
        return dict.__getitem__(inst_dict, attr_name)
    return static_val


def _eval_pure_property_getter(fget: Any, base_val: Any) -> Any:
    pure, has_load_attr, single_self_attr = _analyze_pure_property_getter(fget)
    if not pure:
        return _MISSING
    if not has_load_attr:
        if not isinstance(fget, types.FunctionType):
            return _MISSING
        code = fget.__code__
        if code.co_argcount < 1 or code.co_kwonlyargcount:
            return _MISSING
        try:
            return fget(base_val)
        except Exception:
            return _MISSING
    # Never speculatively call a Python fget containing LOAD_ATTR: doing so can
    # invoke chained properties/descriptors or a custom __getattribute__ twice.
    if single_self_attr is None:
        return _MISSING
    if (
        _static_class_attr(type(base_val), "__getattribute__", object.__getattribute__)
        is not object.__getattribute__
    ):
        return _MISSING
    return _eval_passive_attr(base_val, single_self_attr)


_PTR_SIZE = ctypes.sizeof(ctypes.c_void_p)


def _rptr(addr: int) -> int:
    return ctypes.c_size_t.from_address(addr).value


_CODE_SLOT_CACHE: _IdentityWeakCache[types.CodeType, tuple[dict[str, int], int]] = (
    _IdentityWeakCache()
)


def _get_code_slot_map(code: Any) -> tuple[dict[str, int], int]:
    cached = _CODE_SLOT_CACHE.get(code)
    if cached is not None:
        return cached
    name_to_slot: dict[str, int] = {}
    varnames = code.co_varnames
    nlocals = code.co_nlocals
    for idx in range(min(nlocals, len(varnames))):
        name_to_slot[varnames[idx]] = idx
    slot = nlocals
    for name in code.co_cellvars:
        if name not in name_to_slot:
            name_to_slot[name] = slot
            slot += 1
    for name in code.co_freevars:
        if name not in name_to_slot:
            name_to_slot[name] = slot
            slot += 1
    result = (name_to_slot, slot)
    try:
        _CODE_SLOT_CACHE[code] = result
    except TypeError:
        pass
    return result


def _calibrate_cpython_frame_layout() -> tuple[int, int, int, int | None] | None:
    if (
        platform.python_implementation() != "CPython"
        or sys.version_info < (3, 11)
        or not getattr(sys, "_is_gil_enabled", lambda: True)()
    ):
        return None
    try:
        ptr_size = _PTR_SIZE
        f_frame_off = 3 * ptr_size
        calibrated: list[tuple[int, int, int, int | None] | None] = [None]

        def _verify(
            f: Any,
            arg0: Any,
            loc: Any,
            expected_cell: Any,
        ) -> None:
            ff = _rptr(id(f) + f_frame_off)
            if not ff:
                return
            code = f.f_code
            code_id = id(code)
            code_off: int | None = None
            for cand in (0, 4 * ptr_size):
                if (_rptr(ff + cand) & ~3) == code_id:
                    code_off = cand
                    break
            if code_off is None:
                return

            slot_map, _ = _get_code_slot_map(code)
            arg0_slot = slot_map.get("arg0")
            loc_slot = slot_map.get("loc")
            cell_slot = slot_map.get("s_cell")
            if arg0_slot is None or loc_slot is None or cell_slot is None:
                return

            lp_off: int | None = None
            for cand in range(6 * ptr_size, 14 * ptr_size, ptr_size):
                if (
                    (_rptr(ff + cand + arg0_slot * ptr_size) & ~3) == id(arg0)
                    and (_rptr(ff + cand + loc_slot * ptr_size) & ~3) == id(loc)
                ):
                    lp_off = cand
                    break
            if lp_off is None:
                return

            cell_addr = _rptr(ff + lp_off + cell_slot * ptr_size) & ~3
            if cell_addr != id(expected_cell):
                return

            arg0_addr = _rptr(ff + lp_off + arg0_slot * ptr_size) & ~3
            loc_addr = _rptr(ff + lp_off + loc_slot * ptr_size) & ~3
            arg0_obj = ctypes.cast(arg0_addr, ctypes.py_object).value
            loc_obj = ctypes.cast(loc_addr, ctypes.py_object).value
            cell_obj = ctypes.cast(cell_addr, ctypes.py_object).value
            if (
                arg0_obj is not arg0
                or loc_obj is not loc
                or cell_obj is not expected_cell
                or not isinstance(cell_obj, types.CellType)
            ):
                return

            sp_ptr_off: int | None = None
            if sys.version_info >= (3, 14):
                cand_sp_off = lp_off - 2 * ptr_size
                if cand_sp_off >= 0:
                    sp_val = _rptr(ff + cand_sp_off)
                    if (
                        (ff + lp_off) <= sp_val <= (ff + lp_off + 256 * ptr_size)
                        and (sp_val & (ptr_size - 1)) == 0
                    ):
                        sp_ptr_off = cand_sp_off

            calibrated[0] = (f_frame_off, code_off, lp_off, sp_ptr_off)

        def _probe() -> None:
            s_cell = object()
            s_local = object()

            def _inner(arg0: Any, verify_fn: Any, expected_cell: Any) -> None:
                nonlocal s_cell
                loc = s_local
                if s_cell is None:
                    s_cell = object()
                verify_fn(sys._getframe(), arg0, loc, expected_cell)

            closure = _inner.__closure__
            if not closure:
                return
            cell_idx = _inner.__code__.co_freevars.index("s_cell")
            _inner(object(), _verify, closure[cell_idx])

        _probe()
        return calibrated[0]
    except Exception:
        return None


_FRAME_LAYOUT: tuple[int, int, int, int | None] | None = _calibrate_cpython_frame_layout()


def _read_frame_slot(frame: Any, slot: int, *, is_stack: bool = False) -> Any:
    if _FRAME_LAYOUT is None or slot < 0 or not isinstance(frame, types.FrameType):
        return _MISSING
    f_frame_off, code_off, lp_off, sp_ptr_off = _FRAME_LAYOUT
    ff = _rptr(id(frame) + f_frame_off)
    if not ff:
        return _MISSING
    code = frame.f_code
    if (_rptr(ff + code_off) & ~3) != id(code):
        return _MISSING
    _, nlocalsplus = _get_code_slot_map(code)
    max_slot = nlocalsplus + code.co_stacksize if is_stack else nlocalsplus
    if slot >= max_slot:
        return _MISSING
    if is_stack and sp_ptr_off is not None:
        sp = _rptr(ff + sp_ptr_off)
        if not (ff + lp_off + slot * _PTR_SIZE < sp):
            return _MISSING
    raw = _rptr(ff + lp_off + slot * _PTR_SIZE)
    ptr = raw & ~3
    if not ptr:
        return _MISSING
    return ctypes.cast(ptr, ctypes.py_object).value


def _read_frame_cell(frame: Any, code: Any, varname: str) -> Any:
    slot_map, _ = _get_code_slot_map(code)
    slot = slot_map.get(varname)
    if slot is not None:
        val = _read_frame_slot(frame, slot)
        if type(val) is types.CellType:
            return val
    return None


def _eval_mem_expr(expr: Any, frame: Any) -> Any:
    if expr is None or not isinstance(expr, tuple):
        return _MISSING
    tag = expr[0]
    if tag == "unknown":
        return _MISSING
    if tag == "const":
        return expr[1]
    if tag == "stack":
        slot = expr[1]
        return _read_frame_slot(frame, slot, is_stack=True)
    if tag == "local":
        name = expr[1]
        if _FRAME_LAYOUT is not None and isinstance(frame, types.FrameType):
            slot = _get_code_slot_map(frame.f_code)[0].get(name)
            if slot is not None:
                val = _read_frame_slot(frame, slot)
                if val is _MISSING:
                    return _MISSING
                if type(val) is types.CellType:
                    try:
                        return val.cell_contents
                    except ValueError:
                        return _MISSING
                return val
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
        base_val_type = type(base_val)
        if issubclass(base_val_type, _orig.orig_local):
            tl_dict_desc = _static_class_attr(base_val_type, "__dict__", _MISSING)
            if (
                tl_dict_desc is not _MISSING
                and not _is_standard_instance_dict_descriptor(tl_dict_desc, base_val_type)
            ):
                return _MISSING
            if (
                _static_class_attr(base_val_type, "__getattribute__", None)
                is _orig.orig_local.__getattribute__
            ):
                try:
                    tl_dict = base_val.__dict__
                    if (
                        type(tl_dict) is dict
                        and is_safe_dict_for_lookup(tl_dict)
                        and attr_name in tl_dict
                    ):
                        return dict.__getitem__(tl_dict, attr_name)
                except Exception:
                    pass
        static_val = _static_lookup_type_attr(base_val, attr_name, _MISSING)
        static_val_type = type(static_val)
        if static_val_type is types.MemberDescriptorType:
            try:
                return static_val.__get__(base_val, base_val_type)
            except Exception:
                return _MISSING
        if issubclass(static_val_type, property) and static_val.fget is not None:
            return _eval_pure_property_getter(static_val.fget, base_val)
        if static_val is not _MISSING:
            if _static_class_attr(static_val_type, "__get__", _MISSING) is not _MISSING and (
                _static_class_attr(static_val_type, "__set__", _MISSING) is not _MISSING
                or _static_class_attr(static_val_type, "__delete__", _MISSING) is not _MISSING
            ):
                return _MISSING
        inst_dict = _get_passive_instance_dict(base_val)
        if inst_dict is _MISSING:
            return _MISSING
        if (
            type(inst_dict) is dict
            and is_safe_dict_for_lookup(inst_dict)
            and attr_name in inst_dict
        ):
            return dict.__getitem__(inst_dict, attr_name)
        if static_val is _MISSING:
            return _MISSING
        if _static_class_attr(static_val_type, "__get__", _MISSING) is not _MISSING:
            return _MISSING
        return static_val
    if tag == "subscr":
        base_val = _eval_mem_expr(expr[1], frame)
        key_val = _eval_mem_expr(expr[2], frame)
        if base_val is _MISSING or key_val is _MISSING:
            return _MISSING
        base_type = type(base_val)
        if issubclass(base_type, dict):
            if base_type is not dict and (
                _static_class_attr(base_type, "__missing__", None) is not None
                or _static_class_attr(base_type, "__getitem__", None) is not dict.__getitem__
            ):
                return _MISSING
            canon_key = canonicalize_safe_race_key(key_val)
            if canon_key is _CANONICAL_MISSING:
                return _MISSING
            try:
                if dict.__len__(base_val) == 0 or not is_safe_dict_for_lookup(base_val):
                    return _MISSING
                return dict.__getitem__(base_val, canon_key)
            except Exception:
                return _MISSING
        if issubclass(base_type, list) and type(key_val) is int:
            try:
                return list.__getitem__(base_val, key_val)
            except IndexError:
                return _MISSING
        if issubclass(base_type, collections.deque) and type(key_val) is int:
            try:
                return collections.deque.__getitem__(base_val, key_val)
            except IndexError:
                return _MISSING
        if issubclass(base_type, tuple) and type(key_val) is int:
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
        target_bci_set: tuple[str, ...] | list[str] | None = None,
    ) -> None:
        self.scheduler = scheduler
        self.preempt_on = normalize_preempt_on(preempt_on)
        self.granularity = str(granularity or "full").strip().lower()
        self.project_root = _orig.safe_abspath(os.fspath(project_root)) if project_root else None
        self.include_paths = tuple(_orig.safe_abspath(os.fspath(p)) for p in (include_paths or ()))
        self._real_include_paths = tuple(_orig.safe_realpath(p) for p in self.include_paths)
        self._force_settrace = bool(force_settrace)
        self._use_settrace = False
        self._prev_sys_trace: Any = None
        self._prev_threading_trace: Any = None
        self._has_saved_trace: bool = False
        self._saved_frame_traces: list[tuple[Any, Any, bool]] = []
        self._tool_id: int | None = None
        self._local_event_flag: int = 0
        self._ignored_file_cache: dict[str, bool] = {}
        self._ignored_code_cache: _IdentityWeakCache[types.CodeType, bool] = _IdentityWeakCache()
        self._loc_cache: dict[tuple[str, int], str] = {}
        self._offset_loc_cache: dict[tuple[int, int], str] = {}
        self._line_loc_cache: dict[tuple[int, int], str] = {}
        self._code_loc_keys: _IdentityWeakCache[types.CodeType, tuple[int, set[int], set[int]]] = _IdentityWeakCache()
        self._code_rmw_commits: _IdentityWeakCache[types.CodeType, frozenset[int]] = _IdentityWeakCache()
        self._closure_mutated_cells: _IdentityWeakCache[types.CodeType, frozenset[Any]] = _IdentityWeakCache()
        self._tracked_user_codes: _IdentityWeakSet[types.CodeType] = _IdentityWeakSet()
        self._armed_codes: _IdentityWeakSet[types.CodeType] = _IdentityWeakSet()
        self._watchdog_probe_code: Any = None
        self._seen_dynamic_conflict_count = 0
        self._concurrent_epoch = self._is_concurrent_now()
        try:
            params = inspect.signature(scheduler.yield_point).parameters
            self._yield_supports_rmw_commit = "is_rmw_commit" in params or any(
                p.kind == inspect.Parameter.VAR_KEYWORD for p in params.values()
            )
        except (AttributeError, TypeError, ValueError):
            self._yield_supports_rmw_commit = False
        self._instr_line_cache: _IdentityWeakCache[types.CodeType, list[tuple[int, int, int]]] = _IdentityWeakCache()
        self._code_mem_ops: _IdentityWeakCache[types.CodeType, dict[int, tuple[str, Any, Any]]] = _IdentityWeakCache()
        self._code_contains_ops: _IdentityWeakCache[types.CodeType, frozenset[int]] = _IdentityWeakCache()
        self._code_pure_local: _IdentityWeakCache[types.CodeType, tuple[frozenset[int], frozenset[int]]] = _IdentityWeakCache()
        self._code_shared_ops: _IdentityWeakCache[types.CodeType, frozenset[int]] = _IdentityWeakCache()
        self._in_callback: set[int] = set()
        self._sched_lock = getattr(scheduler, "_sched_lock", None)
        self._os_to_managed = getattr(scheduler, "_os_to_managed", None)
        self._action_table = CodeActionTable()
        self._mem_ring = NativeRingBuffer()
        self._code_action_bitmaps: _IdentityWeakCache[types.CodeType, CodeActionBitmap] = (
            _IdentityWeakCache()
        )
        self._target_bci_set: tuple[str, ...] = tuple(
            dict.fromkeys(str(s).strip() for s in (target_bci_set or ()) if str(s).strip())
        )

    def get_action_bitmap(self, code: Any) -> CodeActionBitmap:
        """Build or return cached CodeActionBitmap and register it in the action table."""
        bm = self._code_action_bitmaps.get(code)
        if bm is None:
            bm = build_action_bitmap(
                code,
                shared_offsets=self._code_shared_ops_for(code),
                mem_offsets=self._code_mem_ops_for(code).keys(),
                rmw_commit_offsets=self._code_rmw_commits_for(code),
            )
            self._code_action_bitmaps[code] = bm
            self._action_table.set_code_bitmap(code, bm)
        return bm

    def lookup_offset_action(self, code: Any, offset: int) -> int:
        """Ensure code bitmap is registered and return action flag for instruction offset."""
        self.get_action_bitmap(code)
        return self._action_table.lookup_action(code, offset)

    def _matches_target_bci(self, code: Any, offset: int) -> bool:
        sched_bci = getattr(self.scheduler, "target_bci_set", ())
        targets = self._target_bci_set
        if not targets and not sched_bci:
            return False
        if targets and sched_bci:
            combined = tuple(dict.fromkeys((*targets, *sched_bci)))
        else:
            combined = targets or sched_bci
        co_name = getattr(code, "co_name", "")
        co_filename = getattr(code, "co_filename", "")
        offset_loc = self._format_offset_loc(code, offset)
        cand_fn = f"{co_name}@{offset}"
        cand_base = f"{os.path.basename(co_filename)}:{co_name}@{offset}"
        cand_loc = f"{offset_loc}@{offset}"
        for entry in combined:
            if entry in (cand_fn, cand_base, cand_loc) or (offset_loc and entry in offset_loc):
                return True
        return False

    def _record_ring_mem_event(
        self,
        obj_id: int,
        key_hash: int,
        code: Any,
        offset: int,
        kind: int,
        is_write: bool,
        label: str,
        loc: str,
    ) -> None:
        try:
            get_mt = getattr(self.scheduler, "get_managed_thread", None)
            mt = get_mt() if callable(get_mt) else None
            tid = int(getattr(mt, "tid", 0) or 0)
            step = int(getattr(self.scheduler, "current_step", 0) or 0)
            flags = FLAG_WRITE if is_write else 0
            if offset in self._code_rmw_commits_for(code):
                flags |= FLAG_RMW
            self._mem_ring.record_mem_event(
                obj_id,
                key_hash,
                tid,
                step,
                id(code),
                offset,
                kind,
                flags,
                label=label,
                loc=loc,
            )
        except Exception:
            pass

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

        with _orig.suspend_blockbuster():
            abs_path = _orig.safe_abspath(filename)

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
                real_path = _orig.safe_realpath(abs_path)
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

    def _track_code_loc_key(self, code: Any) -> tuple[int, set[int], set[int]]:
        entry = self._code_loc_keys.get(code)
        if entry is None:
            cid = id(code)
            off_keys: set[int] = set()
            line_keys: set[int] = set()
            entry = (cid, off_keys, line_keys)
            self._code_loc_keys[code] = entry
            off_cache = self._offset_loc_cache
            line_cache = self._line_loc_cache
            loc_keys = self._code_loc_keys

            def _evict(
                _cid: int = cid,
                _ok: set[int] = off_keys,
                _lk: set[int] = line_keys,
                _entry: tuple[int, set[int], set[int]] = entry,
                _loc_keys: _IdentityWeakCache[types.CodeType, tuple[int, set[int], set[int]]] = loc_keys,
            ) -> None:
                cur = _loc_keys._entries.get(_cid)
                if cur is not None and cur[0]() is not None and cur[1] is not _entry:
                    return
                for k in _ok:
                    off_cache.pop((_cid, k), None)
                for k in _lk:
                    line_cache.pop((_cid, k), None)

            weakref.finalize(code, _evict)
        return entry

    def _format_offset_loc(self, code: Any, offset: int) -> str:
        """Cache normalized source locations per (id(code), offset)."""
        key = (id(code), offset)
        cached = self._offset_loc_cache.get(key)
        if cached is not None:
            return cached
        line_number = self._offset_to_line(code, offset)
        loc = self._format_loc(code.co_filename, line_number)
        self._track_code_loc_key(code)[1].add(offset)
        self._offset_loc_cache[key] = loc
        return loc

    def _format_line_loc(self, code: Any, line_number: int) -> str:
        """Cache normalized source locations per (id(code), line_number)."""
        key = (id(code), line_number)
        cached = self._line_loc_cache.get(key)
        if cached is not None:
            return cached
        loc = self._format_loc(code.co_filename, line_number)
        self._track_code_loc_key(code)[2].add(line_number)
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
    def _analyze_code_mem_ops(
        code: Any,
        *,
        fresh: set[int] | None = None,
        inplace_bracketed: set[int] | None = None,
    ) -> dict[int, tuple[str, Any, Any]]:
        mem_ops: dict[int, tuple[str, Any, Any]] = {}
        try:
            instrs = list(dis.get_instructions(code))
        except Exception:
            return mem_ops

        _, nlocalsplus = _get_code_slot_map(code)
        block_stacks: dict[int, tuple[list[Any], bool]] = {}
        stack: list[Any] = []
        depth_known = True
        scalar_locals: set[Any] = set()
        reachable = True
        kw_names_pending = False

        def _resolve_stack_expr(expr: Any, depth_from_top: int) -> Any:
            if expr is not _UNKNOWN_EXPR and expr != _UNKNOWN_EXPR:
                return expr
            if depth_known and len(stack) >= depth_from_top:
                return ("stack", nlocalsplus + len(stack) - depth_from_top)
            return _UNKNOWN_EXPR

        def _is_scalar(expr: Any) -> bool:
            if expr == ("scalar",):
                return True
            if isinstance(expr, tuple) and len(expr) == 2:
                if expr[0] == "const":
                    return isinstance(expr[1], (int, float, str, bytes, bool, type(None)))
                if expr[0] == "local":
                    return expr[1] in scalar_locals
            return False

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
                saved, saved_depth_known = block_stacks[offset]
                if not reachable:
                    stack = list(saved)
                    depth_known = saved_depth_known
                    reachable = True
                elif len(stack) == len(saved):
                    stack = [a if a == b else _UNKNOWN_EXPR for a, b in zip(stack, saved)]
                    depth_known = depth_known and saved_depth_known
                else:
                    depth_known = False
                kw_names_pending = False
            elif not reachable:
                stack = []
                depth_known = False
                reachable = True
                kw_names_pending = False

            opname = instr.opname
            arg = instr.arg
            argval = instr.argval
            has_jump = instr.opcode in _HAS_JUMP
            fall_eff = _safe_stack_effect(instr.opcode, arg, jump=False if has_jump else None)
            jump_eff = _safe_stack_effect(instr.opcode, arg, jump=True) if has_jump else fall_eff

            if opname in ("LOAD_ATTR", "LOAD_METHOD"):
                base_expr = _resolve_stack_expr(stack[-1] if stack else _UNKNOWN_EXPR, 1)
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
            elif opname in ("LOAD_SUPER_ATTR", "LOAD_ZERO_SUPER_ATTR"):
                base_expr = _resolve_stack_expr(stack[-1] if stack else _UNKNOWN_EXPR, 1)
                is_method = ((arg or 0) & 1) != 0
                attr_name = argval[0] if isinstance(argval, tuple) and argval else argval
                if is_method:
                    if attr_name in _KEYED_CONTAINER_METHODS:
                        fallback_op = (
                            "container_read"
                            if attr_name in _KEYED_READ_METHODS
                            else "container_write"
                        )
                        mem_ops[offset] = (fallback_op, base_expr, "*")
                    elif attr_name in _CONTAINER_WRITE_METHODS:
                        mem_ops[offset] = ("container_write", base_expr, "*")
                    elif attr_name in _CONTAINER_READ_METHODS:
                        mem_ops[offset] = ("container_read", base_expr, "*")
                    else:
                        mem_ops[offset] = ("attr_read", base_expr, attr_name)
                else:
                    mem_ops[offset] = ("attr_read", base_expr, attr_name)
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
                        load_op = mem_ops.get(load_offset)
                        has_stack_load = (
                            (isinstance(bm_base, tuple) and bool(bm_base) and bm_base[0] == "stack")
                            or (
                                bm_base == _UNKNOWN_EXPR
                                and load_op is not None
                                and isinstance(load_op[1], tuple)
                                and bool(load_op[1])
                                and load_op[1][0] == "stack"
                            )
                        )
                        if not has_stack_load:
                            mem_ops.pop(load_offset, None)
                            if (
                                opname in ("CALL", "CALL_METHOD")
                                and not kw_names_pending
                                and argc in (1, 2)
                                and len(stack) >= argc
                            ):
                                key_expr = _resolve_stack_expr(stack[-argc], argc)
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
                base_expr = _resolve_stack_expr(stack[-1] if stack else _UNKNOWN_EXPR, 1)
                mem_ops[offset] = ("attr_write", base_expr, argval)
            elif opname == "BINARY_SUBSCR" or (opname == "BINARY_OP" and arg == 26):
                base_expr = _resolve_stack_expr(
                    stack[-2] if len(stack) >= 2 else _UNKNOWN_EXPR, 2
                )
                key_expr = _resolve_stack_expr(
                    stack[-1] if len(stack) >= 1 else _UNKNOWN_EXPR, 1
                )
                mem_ops[offset] = ("subscr_read", base_expr, key_expr)
            elif opname in ("STORE_SUBSCR", "DELETE_SUBSCR"):
                base_expr = _resolve_stack_expr(
                    stack[-2] if len(stack) >= 2 else _UNKNOWN_EXPR, 2
                )
                key_expr = _resolve_stack_expr(
                    stack[-1] if len(stack) >= 1 else _UNKNOWN_EXPR, 1
                )
                mem_ops[offset] = ("subscr_write", base_expr, key_expr)
            elif opname == "CONTAINS_OP":
                base_expr = _resolve_stack_expr(
                    stack[-1] if len(stack) >= 1 else _UNKNOWN_EXPR, 1
                )
                key_expr = _resolve_stack_expr(
                    stack[-2] if len(stack) >= 2 else _UNKNOWN_EXPR, 2
                )
                mem_ops[offset] = ("subscr_read", base_expr, key_expr)
            elif opname in ("BINARY_SLICE", "STORE_SLICE"):
                base = _resolve_stack_expr(
                    stack[-3] if len(stack) >= 3 else _UNKNOWN_EXPR, 3
                )
                kind = "container_read" if opname == "BINARY_SLICE" else "container_write"
                mem_ops[offset] = (kind, base, "*")
            elif opname in ("LIST_EXTEND", "SET_UPDATE", "DICT_UPDATE", "DICT_MERGE"):
                depth = (arg or 1) + 1
                base = _resolve_stack_expr(
                    stack[-depth] if len(stack) >= depth else _UNKNOWN_EXPR, depth
                )
                mem_ops[offset] = ("container_write", base, "*")
            elif opname.startswith("INPLACE_") or (opname == "BINARY_OP" and arg in range(13, 26)):
                raw_base = stack[-2] if len(stack) >= 2 else _UNKNOWN_EXPR
                base = _resolve_stack_expr(raw_base, 2)
                rhs = stack[-1] if len(stack) >= 1 else _UNKNOWN_EXPR
                if _is_scalar(raw_base):
                    if fresh is not None:
                        fresh.add(offset)
                else:
                    mem_ops[offset] = ("container_write", base, "*")
                    if (
                        inplace_bracketed is not None
                        and isinstance(raw_base, tuple)
                        and raw_base
                        and raw_base[0] in ("attr", "subscr", "global")
                        and _is_scalar(rhs)
                    ):
                        inplace_bracketed.add(offset)
            elif opname in _DEREF_LOAD_OPNAMES:
                mem_ops[offset] = ("deref_read", argval, None)
            elif opname in ("STORE_DEREF", "DELETE_DEREF"):
                mem_ops[offset] = ("deref_write", argval, None)
            elif opname in ("STORE_GLOBAL", "DELETE_GLOBAL", "STORE_NAME", "DELETE_NAME"):
                mem_ops[offset] = ("global_write", None, argval)
            elif opname in ("LOAD_GLOBAL", "LOAD_NAME", "LOAD_FROM_DICT_OR_GLOBALS"):
                mem_ops[offset] = ("global_read", None, argval)

            if fresh is not None and opname in ("LIST_APPEND", "SET_ADD", "MAP_ADD"):
                depth = (arg or 1) + (2 if opname == "MAP_ADD" else 1)
                if len(stack) >= depth and stack[-depth] == ("fresh", opname.split("_")[0]):
                    fresh.add(offset)

            if has_jump and isinstance(argval, int) and argval > offset and argval not in block_stacks:
                j_stack = list(stack)
                _apply_effect(j_stack, jump_eff, opname)
                block_stacks[argval] = (j_stack, depth_known)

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
            elif opname == "STORE_FAST":
                val = stack.pop() if stack else _UNKNOWN_EXPR
                if _is_scalar(val):
                    scalar_locals.add(argval)
                else:
                    scalar_locals.discard(argval)
            elif opname == "STORE_FAST_LOAD_FAST":
                a, b = argval
                val = stack.pop() if stack else _UNKNOWN_EXPR
                if _is_scalar(val):
                    scalar_locals.add(a)
                else:
                    scalar_locals.discard(a)
                stack.append(("local", b))
            elif opname == "STORE_FAST_STORE_FAST":
                a, b = argval
                v1 = stack.pop() if stack else _UNKNOWN_EXPR
                v2 = stack.pop() if stack else _UNKNOWN_EXPR
                if _is_scalar(v1):
                    scalar_locals.add(a)
                else:
                    scalar_locals.discard(a)
                if _is_scalar(v2):
                    scalar_locals.add(b)
                else:
                    scalar_locals.discard(b)
            elif opname in ("LOAD_GLOBAL", "LOAD_NAME"):
                if fall_eff == 2 and sys.version_info < (3, 13):
                    stack.append(_UNKNOWN_EXPR)
                stack.append(("global", argval))
                if fall_eff == 2 and sys.version_info >= (3, 13):
                    stack.append(_UNKNOWN_EXPR)
            elif opname in ("LOAD_CONST", "LOAD_SMALL_INT"):
                stack.append(_UNKNOWN_EXPR if isinstance(argval, types.CodeType) else ("const", argval))
            elif opname.startswith("INPLACE_") or (opname == "BINARY_OP" and arg != 26):
                rhs = stack[-1] if len(stack) >= 1 else _UNKNOWN_EXPR
                lhs = stack[-2] if len(stack) >= 2 else _UNKNOWN_EXPR
                both_scalar = _is_scalar(lhs) and _is_scalar(rhs)
                _apply_effect(stack, fall_eff, opname)
                if both_scalar and stack:
                    stack[-1] = ("scalar",)
            elif fresh is not None and opname in ("BUILD_LIST", "BUILD_SET", "BUILD_MAP", "BUILD_TUPLE"):
                _pop_n(stack, 1 - fall_eff)
                stack.append(("fresh", opname[6:]))
            elif opname in ("CALL", "CALL_FUNCTION") and arg in (1, 2, 3):
                # CPython moved NULL after the callable in 3.13.
                depth = arg + (2 if sys.version_info >= (3, 13) else 1)
                if sys.version_info[:2] == (3, 11):
                    depth = 1  # PRECALL has already consumed the arguments.
                is_range = len(stack) >= depth and stack[-depth] == ("global", "range")
                _apply_effect(stack, fall_eff, opname)
                if is_range and stack:
                    stack[-1] = ("fresh", "range")
            elif opname == "GET_ITER" and stack:
                src = stack.pop()
                if src == ("fresh", "range"):
                    stack.append(("fresh_range_iter",))
                elif fresh is not None and (
                    src in (("fresh", "LIST"), ("fresh", "TUPLE"))
                    or (src[0] == "const" and isinstance(src[1], tuple))
                ):
                    stack.append(("fresh_iter",))
                else:
                    stack.append(_UNKNOWN_EXPR)
            elif opname == "FOR_ITER":
                iter_expr = stack[-1] if stack else _UNKNOWN_EXPR
                is_range_iter = iter_expr == ("fresh_range_iter",)
                if fresh is not None and iter_expr in (("fresh_iter",), ("fresh_range_iter",)):
                    fresh.add(offset)
                _apply_effect(stack, fall_eff, opname)
                if is_range_iter and stack:
                    stack[-1] = ("scalar",)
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
            elif opname == "DUP_TOP_TWO" and len(stack) >= 2:
                stack.extend(stack[-2:])
            elif opname == "ROT_THREE" and len(stack) >= 3:
                stack[-3:] = [stack[-1], stack[-3], stack[-2]]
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
            elif opname in ("LOAD_SUPER_ATTR", "LOAD_ZERO_SUPER_ATTR"):
                base_expr = stack[-1] if stack else _UNKNOWN_EXPR
                _pop_n(stack, 3)
                is_method = ((arg or 0) & 1) != 0
                attr_name = argval[0] if isinstance(argval, tuple) and argval else argval
                if is_method:
                    stack.append(_UNKNOWN_EXPR)
                    if fall_eff == -1:
                        stack.append(_UNKNOWN_EXPR)
                else:
                    stack.append(("attr", base_expr, attr_name))
            elif opname == "LOAD_FROM_DICT_OR_GLOBALS":
                if stack:
                    stack.pop()
                stack.append(("global", argval))
            elif opname == "LOAD_FROM_DICT_OR_DEREF":
                if stack:
                    stack.pop()
                stack.append(("local", argval))
            elif opname == "BINARY_SUBSCR" or (opname == "BINARY_OP" and arg == 26):
                key_expr = stack.pop() if stack else _UNKNOWN_EXPR
                base_expr = stack.pop() if stack else _UNKNOWN_EXPR
                if (
                    base_expr == _UNKNOWN_EXPR
                    or key_expr == _UNKNOWN_EXPR
                    or (
                        isinstance(key_expr, tuple)
                        and len(key_expr) == 2
                        and key_expr[0] == "const"
                        and canonicalize_safe_race_key(key_expr[1]) is _CANONICAL_MISSING
                    )
                ):
                    stack.append(_UNKNOWN_EXPR)
                else:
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

        if any(
            i.opname in ("LIST_APPEND", "SET_ADD", "MAP_ADD")
            or i.opname.startswith("INPLACE_")
            or (i.opname == "BINARY_OP" and i.arg in range(13, 26))
            for i in instrs
        ):
            fresh_local: set[int] = set()
            RewindMonitor._analyze_code_mem_ops(code, fresh=fresh_local)
            for_iter_offsets = {i.offset for i in instrs if i.opname == "FOR_ITER"}
            pure_offsets.update(fresh_local - for_iter_offsets)
        r_idx = 0
        n_ranges = len(line_ranges)
        for instr in instrs:
            offset = instr.offset
            opname = instr.opname
            is_pure = offset in pure_offsets or opname in _PURE_LOCAL_OPNAMES or (
                opname == "BINARY_OP" and instr.arg in range(13)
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
    def _analyze_code_shared_ops(
        code: Any,
        *,
        mutated_derefs: frozenset[Any] | None = None,
        include_untracked_derefs: bool = False,
    ) -> frozenset[int]:
        """Identify instruction offsets that access potentially shared attributes, globals, or subscripts."""
        try:
            instrs = list(dis.get_instructions(code))
        except Exception:
            return frozenset()
        fresh: set[int] = set()
        inplace_bracketed: set[int] = set()
        if any(
            i.opname == "FOR_ITER"
            or i.opname.startswith("INPLACE_")
            or (i.opname == "BINARY_OP" and i.arg in range(13, 26))
            for i in instrs
        ):
            RewindMonitor._analyze_code_mem_ops(
                code, fresh=fresh, inplace_bracketed=inplace_bracketed
            )
        fresh.update(inplace_bracketed)

        if mutated_derefs is None:
            mutated_derefs = frozenset(
                i.argval for i in instrs if i.opname in ("STORE_DEREF", "DELETE_DEREF")
            )

        shared = set()
        # Rewritten asserts interleave helper calls with real user reads.
        # Track the helper callable's stack depth, preserving argument accesses.
        rewritten = "@pytest_ar" in code.co_names
        helpers = []
        after_locals = False
        depth = 0
        for instr in instrs:
            op = instr.opname
            effect = _safe_stack_effect(instr.opcode, instr.arg, jump=False) if rewritten else 0
            helper = after_locals and op == "CONTAINS_OP"
            after_locals = False
            if rewritten and op in ("LOAD_GLOBAL", "LOAD_NAME") and instr.argval in (
                "@pytest_ar", "@py_builtins", "AssertionError"
            ):
                helpers.append((depth, instr.argval))
                helper = True
            elif helpers and op in ("LOAD_ATTR", "LOAD_METHOD") and depth <= helpers[-1][0] + 2:
                helper = True
            elif helpers and op.startswith("CALL") and depth + effect == helpers[-1][0] + 1:
                after_locals = helpers.pop()[1] == "@py_builtins"
                helper = True
            depth += effect
            if helper or instr.offset in fresh:
                continue
            if op in ("LOAD_NAME", "STORE_NAME", "DELETE_NAME") and str(instr.argval).startswith("@py_"):
                continue
            if (
                op in _SHARED_PREEMPT_OPNAMES
                or op.startswith("INPLACE_")
                or (op == "BINARY_OP" and instr.arg in range(13, 27))
                or (
                    op in _DEREF_LOAD_OPNAMES
                    and (include_untracked_derefs or instr.argval in mutated_derefs)
                )
            ):
                shared.add(instr.offset)
        return frozenset(shared)

    def _index_closure_cells(self, code: Any) -> None:
        family = []
        mutated = set()

        def visit(node: types.CodeType) -> None:
            family.append(node)
            freevars = set(node.co_freevars)
            instrs = list(dis.get_instructions(node))
            seen_closure = False
            write_counts: dict[Any, int] = {}
            loop_ranges: list[tuple[int, int]] = [
                (int(i.argval), i.offset)
                for i in instrs
                if isinstance(i.argval, int) and i.opcode in _HAS_JUMP and i.argval < i.offset
            ]
            for i in instrs:
                op = i.opname
                if op in ("MAKE_FUNCTION", "LOAD_CLOSURE"):
                    seen_closure = True
                elif op == "DELETE_DEREF":
                    mutated.add(i.argval)
                elif op == "STORE_DEREF":
                    if i.argval in freevars:
                        mutated.add(i.argval)
                    else:
                        cnt = write_counts.get(i.argval, 0) + 1
                        write_counts[i.argval] = cnt
                        in_loop = any(lo <= i.offset <= hi for lo, hi in loop_ranges)
                        if seen_closure or cnt > 1 or in_loop:
                            mutated.add(i.argval)
            for child in node.co_consts:
                if isinstance(child, types.CodeType):
                    visit(child)

        visit(code)
        for node in family:
            cells = mutated.intersection(node.co_freevars + node.co_cellvars)
            self._closure_mutated_cells[node] = frozenset(cells)

    @staticmethod
    def _analyze_code_rmw_commits(code: Any) -> frozenset[int]:
        """Match symbolic locations across temporaries and CTA fall-through edges."""
        reads = set()
        commits = set()
        ops = RewindMonitor._analyze_code_mem_ops(code)
        for instr in dis.get_instructions(code):
            if instr.opname in _UNCONDITIONAL_TERM_OPS:
                reads.clear()
            access = ops.get(instr.offset)
            if access is None:
                continue
            kind, base, key = access
            family, _, action = kind.partition("_")
            if family == "container" or base == _UNKNOWN_EXPR or key == _UNKNOWN_EXPR:
                continue
            location = (family, base, key)
            if action == "read":
                reads.add(location)
            elif action == "write":
                if location in reads and instr.opname.startswith("STORE_"):
                    commits.add(instr.offset)
                reads.discard(location)
        return frozenset(commits)

    def _code_rmw_commits_for(self, code: Any) -> frozenset[int]:
        cached = self._code_rmw_commits.get(code)
        if cached is None:
            cached = self._analyze_code_rmw_commits(code)
            self._code_rmw_commits[code] = cached
        return cached

    def _code_shared_ops_for(self, code: Any) -> frozenset[int]:
        cached = self._code_shared_ops.get(code)
        if cached is None:
            if code.co_cellvars and code not in self._closure_mutated_cells:
                self._index_closure_cells(code)
            mutated = self._closure_mutated_cells.get(code)
            cached = self._analyze_code_shared_ops(
                code,
                mutated_derefs=mutated,
                include_untracked_derefs=(mutated is None and self._race_monitoring_active()),
            )
            self._code_shared_ops[code] = cached
        return cached

    def _code_mem_ops_for(self, code: Any) -> dict[int, tuple[str, Any, Any]]:
        cached = self._code_mem_ops.get(code)
        if cached is None:
            cached = self._analyze_code_mem_ops(code)
            self._code_mem_ops[code] = cached
        return cached

    def _code_contains_ops_for(self, code: Any) -> frozenset[int]:
        cached = self._code_contains_ops.get(code)
        if cached is None:
            try:
                cached = frozenset(
                    ins.offset for ins in dis.get_instructions(code) if ins.opname == "CONTAINS_OP"
                )
            except Exception:
                cached = frozenset()
            self._code_contains_ops[code] = cached
        return cached

    def _normalize_race_sub_key(self, raw_key: Any, base_obj: Any = _MISSING) -> Any:
        if raw_key is _MISSING:
            return "*"
        if base_obj is not _MISSING:
            raw_key = normalize_subscript_key(base_obj, raw_key)
        if _is_race_key_primitive(raw_key):
            return raw_key
        return resolve_nonprimitive_race_key(raw_key, self.scheduler.alloc_race_obj_id)

    def _race_monitoring_active(self) -> bool:
        return bool(
            self.scheduler.detect_races
            or getattr(self.scheduler, "detect_check_then_act", False)
        )

    def _can_skip_race_check(self) -> bool:
        if getattr(self.scheduler, "_in_turbo_prefix", False):
            return True
        if (
            getattr(self.scheduler, "_active_asyncio_tasks", 0) > 1
            or getattr(self.scheduler, "_saw_multiple_asyncio_tasks", False)
        ):
            return False
        if getattr(self.scheduler, "_has_unjoined_finished_threads", False):
            return False
        if self.scheduler._next_tid <= 1:
            return True
        return not self._has_peers() and not getattr(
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

        if op_kind in ("deref_read", "deref_write"):
            cell = _read_frame_cell(frame, code, base_expr) if isinstance(base_expr, str) else None
            loc = self._format_offset_loc(code, offset)
            is_write = op_kind == "deref_write"
            if cell is not None:
                cell_id = self.scheduler.alloc_race_obj_id(cell, "cell")
                key = ("deref_cell", id(cell), base_expr)
                obj_label = f"{cell_id}:{base_expr}"
                ring_obj_addr = id(cell)
            else:
                module = self.scheduler.alloc_race_obj_id(frame.f_globals, "mod")
                key = ("deref", module, code.co_filename, base_expr)
                obj_label = f"cell:{base_expr}"
                ring_obj_addr = id(code)
            self.scheduler.record_mem_access(key, obj_label, is_write, loc)
            self._record_ring_mem_event(
                ring_obj_addr,
                stable_key_hash(base_expr),
                code,
                offset,
                KIND_DEREF_WRITE if is_write else KIND_DEREF_READ,
                is_write,
                obj_label,
                loc,
            )
            return True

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
                if issubclass(type(f_globals[name]), _IGNORED_OBJ_TYPES):
                    return True
            loc = self._format_offset_loc(code, offset)
            mod_id = self.scheduler.alloc_race_obj_id(f_globals, "mod")
            obj_key = ("global", mod_id, name)
            obj_label = f"global:{mod_name}.{name}" if mod_name else f"global:{name}"
            is_write = op_kind == "global_write"
            self.scheduler.record_mem_access(obj_key, obj_label, is_write, loc)
            self._record_ring_mem_event(
                id(f_globals),
                stable_key_hash(name),
                code,
                offset,
                KIND_GLOBAL_WRITE if is_write else KIND_GLOBAL_READ,
                is_write,
                obj_label,
                loc,
            )
            return True

        if op_kind in ("attr_read", "attr_write"):
            base_obj = _eval_mem_expr(base_expr, frame)
            if base_obj is _MISSING or base_obj is None:
                return True
            base_obj_type = type(base_obj)
            if (
                issubclass(base_obj_type, _IGNORED_OBJ_TYPES)
                or issubclass(base_obj_type, _CONTAINER_TYPES)
                or issubclass(base_obj_type, (frozenset, tuple))
                or issubclass(base_obj_type, _PRIMITIVE_TYPES)
            ):
                return True
            mod_name = getattr(base_obj_type, "__module__", "") or ""
            if _is_ignored_mod(mod_name) or mod_name == "_thread":
                return True
            attr_name = attr_or_key_expr
            if not isinstance(attr_name, str):
                return True
            if op_kind == "attr_read":
                if attr_name.startswith("__") and attr_name.endswith("__"):
                    return True
                static_val = _static_lookup_type_attr(base_obj, attr_name, None)
                if static_val is None:
                    inst_dict = _get_passive_instance_dict(base_obj)
                    if (
                        type(inst_dict) is dict
                        and is_safe_dict_for_lookup(inst_dict)
                        and attr_name in inst_dict
                    ):
                        static_val = dict.__getitem__(inst_dict, attr_name)
                if issubclass(type(static_val), _ATTR_SKIP_STATIC_TYPES):
                    return True
            loc = self._format_offset_loc(code, offset)
            obj_id = self.scheduler.alloc_race_obj_id(base_obj, base_obj_type.__name__)
            obj_key = ("attr", obj_id, attr_name)
            obj_label = f"{obj_id}.{attr_name}"
            is_write = op_kind == "attr_write"
            self.scheduler.record_mem_access(obj_key, obj_label, is_write, loc)
            self._record_ring_mem_event(
                id(base_obj),
                stable_key_hash(attr_name),
                code,
                offset,
                KIND_ATTR_WRITE if is_write else KIND_ATTR_READ,
                is_write,
                obj_label,
                loc,
            )
            return True

        if op_kind in ("subscr_read", "subscr_write", "container_read", "container_write"):
            base_obj = _eval_mem_expr(base_expr, frame)
            if base_obj is _MISSING or not issubclass(type(base_obj), _CONTAINER_TYPES):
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
            elif (
                not issubclass(type(base_obj), dict)
                and offset in self._code_contains_ops_for(code)
            ):
                k = "*"
            else:
                k = self._normalize_race_sub_key(
                    _eval_mem_expr(attr_or_key_expr, frame),
                    base_obj=base_obj,
                )
            obj_key = ("subscr", cid, k)
            obj_label = f"{cid}[*]" if (type(k) is str and k == "*") else f"{cid}[{k!r}]"
            is_write = op_kind in ("subscr_write", "container_write")
            self.scheduler.record_mem_access(
                obj_key, obj_label, is_write, loc, container_id=cid, sub_key=k
            )
            self._record_ring_mem_event(
                id(base_obj),
                stable_key_hash(k),
                code,
                offset,
                KIND_SUBSCR_WRITE if is_write else KIND_SUBSCR_READ,
                is_write,
                obj_label,
                loc,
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
        is_rmw_commit: bool = False,
    ) -> None:
        os_to_managed = self._os_to_managed
        if os_to_managed is not None:
            mt = os_to_managed.get(ident)
            if getattr(mt, "in_bootstrap", False):
                return
        if not self._has_peers():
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
            if is_rmw_commit and self._yield_supports_rmw_commit:
                self.scheduler.yield_point(op=op, loc=loc, kind="STEP", is_rmw_commit=True)
            else:
                self.scheduler.yield_point(op=op, loc=loc, kind="STEP")
        finally:
            self._in_callback.discard(ident)

    def _matches_conflict_site(self, loc: str) -> bool:
        self._conflict_sites()
        sites = self.scheduler.conflict_sites
        return loc in getattr(self.scheduler, "_dynamic_conflict_locs", ()) or (
            bool(sites) and any(site in loc for site in sites)
        )

    def on_dynamic_conflict_loc_added(self, loc: str) -> None:
        self._seen_dynamic_conflict_count = len(getattr(self.scheduler, "_dynamic_conflict_locs", ()))
        if self._tool_id is not None and hasattr(sys, "monitoring"):
            sys.monitoring.restart_events()

    def _conflict_sites(self) -> Any:
        dynamic = getattr(self.scheduler, "_dynamic_conflict_locs", ())
        if len(dynamic) > self._seen_dynamic_conflict_count:
            self.on_dynamic_conflict_loc_added("")
        return self.scheduler.conflict_sites or dynamic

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
        ident = _orig_get_ident()
        sched = self.scheduler
        if ident == sched.watchdog_ident or ident in _INTERNAL_OS_IDENTS:
            return None
        ignored_cache = self._ignored_code_cache
        ignored = ignored_cache.get(code)
        if ignored is None:
            ignored = self._is_ignored_code(code)
        if ignored:
            return _MONITORING_DISABLE
        if self.granularity == "sync":
            return _MONITORING_DISABLE

        if ident in self._in_callback:
            return None
        sched_lock = self._sched_lock
        if sched_lock is not None and sched_lock.owner_tid == ident:
            return None

        os_to_managed = self._os_to_managed
        if os_to_managed is not None:
            mt = os_to_managed.get(ident)
            if mt is None or getattr(mt, "state", None) == "finished":
                self._report_unmanaged_and_abort(ident, code.co_filename, line_number, code.co_name)
        elif not sched.is_managed_os_thread(ident):
            self._report_unmanaged_and_abort(ident, code.co_filename, line_number, code.co_name)

        gc_chaos = sched.gc_chaos
        conflict_sites = self._conflict_sites()
        if not gc_chaos:
            pure_entry = self._code_pure_local.get(code)
            if pure_entry is None:
                pure_entry = self._code_pure_local_for(code)
            if line_number in pure_entry[1]:
                if not conflict_sites or not self._matches_conflict_site(
                    self._format_line_loc(code, line_number)
                ):
                    return _MONITORING_DISABLE

        if not self._has_thread_peers() and not gc_chaos:
            sched._progress_counter += 1
            return None

        self._maybe_yield_step(ident=ident, op="line", code=code, line_number=line_number)
        return None

    def arm_watchdog_probe(self, code: Any) -> bool:
        """Temporarily arm a single instruction/trace probe to detect Python bytecode progress."""
        if code is None:
            return False
        if self._use_settrace:
            self._watchdog_probe_code = code
            return True
        tid = self._tool_id
        if tid is None or not hasattr(sys, "monitoring"):
            return False
        m = sys.monitoring
        self._watchdog_probe_code = code
        if not (self._local_event_flag & m.events.INSTRUCTION):
            m.register_callback(tid, m.events.INSTRUCTION, self._on_instruction)
        prev = m.get_local_events(tid, code)
        if not (prev & m.events.INSTRUCTION):
            m.set_local_events(tid, code, prev | m.events.INSTRUCTION)
        m.restart_events()
        return True

    def _on_instruction(self, code: Any, instruction_offset: int) -> Any:
        ident = _orig_get_ident()
        sched = self.scheduler
        if ident == sched.watchdog_ident or ident in _INTERNAL_OS_IDENTS:
            return None
        if code is self._watchdog_probe_code:
            self._watchdog_probe_code = None
            sched._progress_counter += 1
            if self._tool_id is not None and code not in self._armed_codes:
                sys.monitoring.set_local_events(self._tool_id, code, 0)
                return None
            if not (self._local_event_flag & sys.monitoring.events.INSTRUCTION):
                if self._tool_id is not None:
                    prev = sys.monitoring.get_local_events(self._tool_id, code)
                    sys.monitoring.set_local_events(
                        self._tool_id, code, prev & ~sys.monitoring.events.INSTRUCTION
                    )
                return None
        ignored_cache = self._ignored_code_cache
        ignored = ignored_cache.get(code)
        if ignored is None:
            ignored = self._is_ignored_code(code)
        if ignored:
            return _MONITORING_DISABLE

        if ident in self._in_callback:
            return None
        sched_lock = self._sched_lock
        if sched_lock is not None and sched_lock.owner_tid == ident:
            return None

        os_to_managed = self._os_to_managed
        if os_to_managed is not None:
            mt = os_to_managed.get(ident)
            if mt is None or getattr(mt, "state", None) == "finished":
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

        gc_chaos = sched.gc_chaos
        conflict_sites = self._conflict_sites()
        is_surgical = self._matches_target_bci(code, instruction_offset)
        if preempt_on == "shared-op":
            shared_ops = self._code_shared_ops.get(code)
            if shared_ops is None:
                shared_ops = self._code_shared_ops_for(code)
            is_shared = instruction_offset in shared_ops
            if not is_shared and not conflict_sites and not is_surgical and not race_active and not gc_chaos:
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
            if not is_shared and not is_conflict and not is_surgical and not gc_chaos:
                return None if has_race_op else _MONITORING_DISABLE
            if not self._has_thread_peers() and not gc_chaos:
                sched._progress_counter += 1
                return None
            is_rmw = (instruction_offset in self._code_rmw_commits_for(code)) or (
                is_surgical and getattr(sched, "strategy", "") == "surgical"
            )
            self._maybe_yield_step(
                ident=ident,
                op="shared_op",
                code=code,
                line_number=0,
                offset=instruction_offset,
                is_rmw_commit=is_rmw,
            )
            return None

        has_race_op = False
        if race_active:
            mem_ops = self._code_mem_ops.get(code)
            if mem_ops is None:
                mem_ops = self._code_mem_ops_for(code)
            has_race_op = instruction_offset in mem_ops
        if not gc_chaos and not has_race_op and not is_surgical:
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

        if not self._has_thread_peers() and not gc_chaos:
            sched._progress_counter += 1
            return None

        is_rmw = (instruction_offset in self._code_rmw_commits_for(code)) or (
            is_surgical and getattr(sched, "strategy", "") == "surgical"
        )
        self._maybe_yield_step(
            ident=ident,
            op="instr",
            code=code,
            line_number=0,
            offset=instruction_offset,
            is_rmw_commit=is_rmw,
        )
        return None

    def _configure_trace_frame(self, frame: Any) -> Any:
        if self.preempt_on in ("shared-op", "instruction") or self._race_monitoring_active():
            frame.f_trace_opcodes = True
        return self._trace_local

    def _trace_dispatch(self, frame: Any, event: str, arg: Any) -> Any:
        if not self._use_settrace or event != "call":
            return None
        if self._is_ignored_code(frame.f_code):
            return None
        ident = _orig.orig_get_ident()
        if self._is_internal_thread(ident):
            return None
        if not self.scheduler.is_managed_os_thread(ident):
            self._report_unmanaged_and_abort(
                ident, frame.f_code.co_filename, frame.f_lineno, frame.f_code.co_name
            )
        return self._configure_trace_frame(frame)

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
        if code is self._watchdog_probe_code:
            self._watchdog_probe_code = None
            self.scheduler._progress_counter += 1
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
                is_conflict = bool(self._conflict_sites()) and self._matches_conflict_site(
                    self._format_offset_loc(code, offset)
                )
                is_surgical = self._matches_target_bci(code, offset)
                is_rmw = (offset in self._code_rmw_commits_for(code)) or (
                    is_surgical and getattr(self.scheduler, "strategy", "") == "surgical"
                )
                if self.preempt_on == "shared-op":
                    should_step = (
                        offset in self._code_shared_ops_for(code)
                        or is_conflict
                        or is_surgical
                        or (self.scheduler.gc_chaos and self.scheduler.live_thread_count <= 1)
                    )
                    op = "shared_op"
                else:
                    pure_offsets, _ = self._code_pure_local_for(code)
                    should_step = offset not in pure_offsets or is_conflict or is_surgical
                    op = "instr"
                if should_step:
                    if self.scheduler.live_thread_count <= 1 and not self.scheduler.gc_chaos:
                        self.scheduler._progress_counter += 1
                    else:
                        self._maybe_yield_step(
                            ident=ident,
                            op=op,
                            code=code,
                            line_number=frame.f_lineno,
                            offset=offset,
                            is_rmw_commit=is_rmw,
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

    def _has_thread_peers(self) -> bool:
        return self.scheduler.live_thread_count > 1

    def _has_peers(self) -> bool:
        return self.scheduler.live_thread_count > 1

    def _is_concurrent_now(self) -> bool:
        return bool(
            self._has_peers()
            or self.scheduler.gc_chaos
            or self.preempt_on == "instruction"
            or (
                self._race_monitoring_active()
                and (
                    self.scheduler._next_tid > 1
                    or getattr(self.scheduler, "_active_asyncio_tasks", 0) > 1
                    or getattr(self.scheduler, "_saw_multiple_asyncio_tasks", False)
                    or getattr(self.scheduler, "_has_unjoined_finished_threads", False)
                )
            )
        )

    def _eligible(self, code: Any) -> bool:
        return bool(
            self.preempt_on != "shared-op" or self.scheduler.gc_chaos
            or self._conflict_sites() or self._race_monitoring_active()
            or self._target_bci_set or getattr(self.scheduler, "target_bci_set", ())
            or self._code_shared_ops_for(code)
        )

    def _arm(self, code: Any) -> None:
        if self._tool_id is not None and code not in self._armed_codes:
            sys.monitoring.set_local_events(self._tool_id, code, self._local_event_flag)
            self._armed_codes.add(code)

    def _on_py_start(self, code: Any, instruction_offset: int) -> Any:
        ident = _orig_get_ident()
        sched = self.scheduler
        if ident == sched.watchdog_ident or ident in _INTERNAL_OS_IDENTS:
            return None
        if self._is_ignored_code(code):
            return _MONITORING_DISABLE
        if ident in self._in_callback or (
            self._sched_lock is not None and self._sched_lock.owner_tid == ident
        ):
            return None
        managed = self._os_to_managed
        if managed is not None:
            mt = managed.get(ident)
            is_managed = mt is not None and getattr(mt, "state", None) != "finished"
        else:
            is_managed = sched.is_managed_os_thread(ident)
        if not is_managed:
            self._report_unmanaged_and_abort(
                ident, code.co_filename, self._offset_to_line(code, instruction_offset), code.co_name
            )
        if code not in self._tracked_user_codes:
            if code.co_cellvars and code not in self._closure_mutated_cells:
                self._index_closure_cells(code)
            if self._eligible(code):
                self._tracked_user_codes.add(code)
                if self._concurrent_epoch:
                    self._arm(code)
        elif self._concurrent_epoch and code not in self._armed_codes:
            self._arm(code)
        return None

    _on_py_resume = _on_py_start

    def _on_py_throw(self, code: Any, instruction_offset: int, _exception: Any) -> Any:
        # PEP 669 PY_THROW cannot return sys.monitoring.DISABLE (raises ValueError);
        # run the same managed-thread validation & local arming and always return None.
        self._on_py_start(code, instruction_offset)
        return None

    def _arm_existing_frames(self) -> None:
        for frame in sys._current_frames().values():
            while frame is not None:
                code = frame.f_code
                if not self._is_ignored_code(code):
                    if code.co_cellvars and code not in self._closure_mutated_cells:
                        self._index_closure_cells(code)
                    if self._eligible(code):
                        self._tracked_user_codes.add(code)
                frame = frame.f_back
        for code in list(self._tracked_user_codes):
            self._arm(code)

    def on_concurrency_epoch_changed(self, concurrent: bool) -> None:
        previous = self._concurrent_epoch
        multi_threads = self.scheduler.live_thread_count > 1
        has_unjoined = bool(getattr(self.scheduler, "_has_unjoined_finished_threads", False))
        self._concurrent_epoch = bool(
            multi_threads
            or self.scheduler.gc_chaos
            or self.preempt_on == "instruction"
            or (
                self._race_monitoring_active()
                and (
                    concurrent
                    or has_unjoined
                    or getattr(self.scheduler, "_saw_multiple_asyncio_tasks", False)
                )
            )
        )
        if self._tool_id is None or self._use_settrace or previous == self._concurrent_epoch:
            return
        if self._concurrent_epoch:
            self._arm_existing_frames()
            restart = getattr(sys.monitoring, "restart_events", None)
            if restart is not None:
                restart()
        else:
            for code in list(self._armed_codes):
                sys.monitoring.set_local_events(self._tool_id, code, 0)
            self._armed_codes.clear()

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
            self._local_event_flag = m.events.INSTRUCTION
            m.register_callback(chosen_id, m.events.INSTRUCTION, self._on_instruction)
        elif self.preempt_on in ("instruction", "shared-op"):
            self._local_event_flag = m.events.INSTRUCTION
            m.register_callback(chosen_id, m.events.INSTRUCTION, self._on_instruction)
        elif self._race_monitoring_active():
            self._local_event_flag = m.events.LINE | m.events.INSTRUCTION
            m.register_callback(chosen_id, m.events.LINE, self._on_line)
            m.register_callback(chosen_id, m.events.INSTRUCTION, self._on_instruction)
        else:
            self._local_event_flag = m.events.LINE
            m.register_callback(chosen_id, m.events.LINE, self._on_line)

        m.register_callback(chosen_id, m.events.PY_START, self._on_py_start)
        m.register_callback(chosen_id, m.events.PY_RESUME, self._on_py_resume)
        m.register_callback(chosen_id, m.events.PY_THROW, self._on_py_throw)
        self._concurrent_epoch = self._is_concurrent_now()
        m.set_events(chosen_id, m.events.PY_START | m.events.PY_RESUME | m.events.PY_THROW)
        if self._concurrent_epoch:
            self._arm_existing_frames()
        m.restart_events()

    def _start_settrace(self) -> None:
        if not self._has_saved_trace:
            self._prev_sys_trace = sys.gettrace()
            self._prev_threading_trace = (
                threading.gettrace()
                if hasattr(threading, "gettrace")
                else getattr(threading, "_trace_hook", None)
            )
            self._saved_frame_traces = []
            cur_ident = _orig_get_ident()
            seen_frames: set[int] = set()
            for tid, frame in sys._current_frames().items():
                if self._is_internal_thread(tid):
                    continue
                if tid != cur_ident and not self.scheduler.is_managed_os_thread(tid):
                    continue
                while frame is not None:
                    fid = id(frame)
                    if fid not in seen_frames:
                        seen_frames.add(fid)
                        code = frame.f_code
                        if not self._is_ignored_code(code) and self._eligible(code):
                            self._saved_frame_traces.append(
                                (frame, frame.f_trace, bool(frame.f_trace_opcodes))
                            )
                            self._configure_trace_frame(frame)
                            frame.f_trace = self._trace_local
                    frame = frame.f_back
            self._has_saved_trace = True
        self._use_settrace = True
        threading.settrace(self._trace_dispatch)
        sys.settrace(self._trace_dispatch)

    def start(self) -> None:
        if self.granularity == "sync" and not self._race_monitoring_active():
            return
        try:
            if not self._force_settrace and hasattr(sys, "monitoring"):
                self._start_monitoring()
            else:
                self._start_settrace()
        except BaseException:
            try:
                self.stop()
            except Exception:
                pass
            raise

    def stop(self) -> None:
        if self._use_settrace or self._has_saved_trace:
            self._use_settrace = False
            saved_frames = self._saved_frame_traces
            self._saved_frame_traces = []
            for frame, prev_trace, prev_opcodes in saved_frames:
                try:
                    cur_trace = frame.f_trace
                    if cur_trace is None or (
                        isinstance(cur_trace, types.MethodType)
                        and cur_trace.__self__ is self
                        and cur_trace.__func__ is RewindMonitor._trace_local
                    ):
                        frame.f_trace = prev_trace
                        frame.f_trace_opcodes = prev_opcodes
                except Exception:
                    pass
            prev_sys = self._prev_sys_trace
            prev_threading = self._prev_threading_trace
            self._prev_sys_trace = None
            self._prev_threading_trace = None
            self._has_saved_trace = False
            try:
                sys.settrace(prev_sys)
            finally:
                threading.settrace(prev_threading)

        if self._tool_id is None:
            return
        m = sys.monitoring
        tid = self._tool_id
        self._tool_id = None
        local_flag = self._local_event_flag
        self._local_event_flag = 0
        try:
            try:
                m.set_events(tid, 0)
            except Exception:
                pass
            if self._watchdog_probe_code is not None:
                try:
                    m.set_local_events(tid, self._watchdog_probe_code, 0)
                except Exception:
                    pass
                self._watchdog_probe_code = None
            for code in list(self._armed_codes):
                try:
                    m.set_local_events(tid, code, 0)
                except Exception:
                    pass
            self._armed_codes.clear()
            self._tracked_user_codes.clear()
            events_to_clear = [
                m.events.PY_START,
                m.events.PY_RESUME,
                m.events.PY_THROW,
                m.events.INSTRUCTION,
            ]
            if local_flag & m.events.LINE:
                events_to_clear.append(m.events.LINE)
            for ev in events_to_clear:
                try:
                    m.register_callback(tid, ev, None)
                except Exception:
                    pass
            try:
                m.restart_events()
            except Exception:
                pass
        finally:
            try:
                m.free_tool_id(tid)
            except Exception:
                pass
