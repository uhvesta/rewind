"""Universal CACHE=0-skipping bytecode decoder and 2-bit action bitmap builder.

Supports CPython 3.11, 3.12, 3.13, and 3.14 without version-specific inline
cache-entry count tables, plus ``co_exceptiontable`` varint decoding and
``.pyc`` unmarshaling.
"""

from __future__ import annotations

import dis
import marshal
import sys
import types
from collections.abc import Iterable, Iterator, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

ACTION_DISABLE = 0
ACTION_MEM_TRACE = 1
ACTION_SHARED_PREEMPT = 2
ACTION_RMW_COMMIT = 3

__all__ = [
    "ACTION_DISABLE",
    "ACTION_MEM_TRACE",
    "ACTION_SHARED_PREEMPT",
    "ACTION_RMW_COMMIT",
    "CodeActionBitmap",
    "DecodedInstruction",
    "ExceptionTableEntry",
    "build_action_bitmap",
    "decode_co_code",
    "decode_exception_table",
    "decode_pyc_bytes",
    "decode_pyc_file",
    "iter_code_objects",
]

_MEM_TRACE_OPNAMES = frozenset(
    {
        "LOAD_ATTR",
        "LOAD_METHOD",
        "STORE_ATTR",
        "DELETE_ATTR",
        "LOAD_SUPER_ATTR",
        "LOAD_ZERO_SUPER_ATTR",
        "LOAD_GLOBAL",
        "STORE_GLOBAL",
        "DELETE_GLOBAL",
        "LOAD_NAME",
        "STORE_NAME",
        "DELETE_NAME",
        "LOAD_FROM_DICT_OR_GLOBALS",
        "BINARY_SUBSCR",
        "STORE_SUBSCR",
        "DELETE_SUBSCR",
        "BINARY_SLICE",
        "STORE_SLICE",
        "LOAD_DEREF",
        "STORE_DEREF",
        "DELETE_DEREF",
        "LOAD_CLASSDEREF",
        "LOAD_FROM_DICT_OR_DEREF",
    }
)

_SHARED_PREEMPT_OPNAMES = frozenset(
    {
        "LOAD_ATTR",
        "LOAD_METHOD",
        "STORE_ATTR",
        "DELETE_ATTR",
        "LOAD_SUPER_ATTR",
        "LOAD_ZERO_SUPER_ATTR",
        "LOAD_GLOBAL",
        "STORE_GLOBAL",
        "DELETE_GLOBAL",
        "LOAD_NAME",
        "STORE_NAME",
        "DELETE_NAME",
        "LOAD_FROM_DICT_OR_GLOBALS",
        "BINARY_SUBSCR",
        "STORE_SUBSCR",
        "DELETE_SUBSCR",
        "BINARY_SLICE",
        "STORE_SLICE",
        "STORE_DEREF",
        "DELETE_DEREF",
        "FOR_ITER",
        "LIST_EXTEND",
        "SET_UPDATE",
        "DICT_UPDATE",
        "DICT_MERGE",
        "CONTAINS_OP",
        "YIELD_VALUE",
        "SEND",
        "LOAD_SPECIAL",
        "CALL",
        "CALL_KW",
        "CALL_FUNCTION_EX",
        "CALL_METHOD",
        "CALL_FUNCTION",
        "CALL_FUNCTION_KW",
    }
)

_UNCONDITIONAL_TERM_OPNAMES = frozenset(
    {
        "RETURN_VALUE",
        "RETURN_CONST",
        "RAISE_VARARGS",
        "RERAISE",
        "JUMP",
        "JUMP_FORWARD",
        "JUMP_BACKWARD",
        "JUMP_BACKWARD_NO_INTERRUPT",
        "JUMP_ABSOLUTE",
        "JUMP_NO_INTERRUPT",
    }
)

_ATTR_READ_OPNAMES = frozenset(
    {"LOAD_ATTR", "LOAD_METHOD", "LOAD_SUPER_ATTR", "LOAD_ZERO_SUPER_ATTR"}
)
_GLOBAL_READ_OPNAMES = frozenset(
    {"LOAD_GLOBAL", "LOAD_NAME", "LOAD_FROM_DICT_OR_GLOBALS"}
)
_DEREF_READ_OPNAMES = frozenset(
    {"LOAD_DEREF", "LOAD_CLASSDEREF", "LOAD_FROM_DICT_OR_DEREF"}
)
_NAME_DIRECT_OPNAMES = frozenset(
    {
        "STORE_ATTR",
        "DELETE_ATTR",
        "LOAD_METHOD",
        "STORE_GLOBAL",
        "DELETE_GLOBAL",
        "LOAD_NAME",
        "STORE_NAME",
        "DELETE_NAME",
        "IMPORT_NAME",
        "IMPORT_FROM",
        "LOAD_FROM_DICT_OR_GLOBALS",
    }
)
_FAST_OPNAMES = frozenset(
    {
        "LOAD_FAST",
        "LOAD_FAST_CHECK",
        "LOAD_FAST_AND_CLEAR",
        "LOAD_FAST_BORROW",
        "STORE_FAST",
        "DELETE_FAST",
    }
)
_FAST_PAIR_OPNAMES = frozenset(
    {
        "LOAD_FAST_LOAD_FAST",
        "LOAD_FAST_BORROW_LOAD_FAST_BORROW",
        "STORE_FAST_LOAD_FAST",
        "STORE_FAST_STORE_FAST",
    }
)
_DEREF_OPNAMES = frozenset(
    {
        "LOAD_DEREF",
        "STORE_DEREF",
        "DELETE_DEREF",
        "LOAD_CLASSDEREF",
        "LOAD_CLOSURE",
        "LOAD_FROM_DICT_OR_DEREF",
        "MAKE_CELL",
    }
)
_BACKWARD_JUMP_EXACT = frozenset({"END_ASYNC_FOR", "INSTRUMENTED_END_ASYNC_FOR"})
_NB_SUBSCR = 26


@dataclass(slots=True)
class DecodedInstruction:
    """Single decoded CPython bytecode instruction."""

    offset: int
    start_offset: int
    opcode: int
    opname: str
    arg: int | None
    argval: Any
    argrepr: str
    is_jump: bool
    jump_target: int | None
    cache_words: int
    next_offset: int


@dataclass(slots=True)
class ExceptionTableEntry:
    """Decoded entry from CPython 3.11+ ``co_exceptiontable``."""

    start: int
    end: int
    target: int
    depth: int
    lasti: bool


@dataclass(slots=True)
class CodeActionBitmap:
    """Compact 2-bit-per-word bytecode action bitmap."""

    code_len: int
    bitmap: bytearray

    def get(self, offset: int) -> int:
        """Return the 2-bit action at ``offset``, or ``ACTION_DISABLE`` if out of range."""
        if offset < 0 or offset >= self.code_len:
            return ACTION_DISABLE
        word_idx = offset >> 1
        byte_idx = word_idx >> 2
        if byte_idx >= len(self.bitmap):
            return ACTION_DISABLE
        shift = (word_idx & 3) << 1
        return (self.bitmap[byte_idx] >> shift) & 0x3

    def set(self, offset: int, action: int) -> None:
        """Set the 2-bit action at ``offset``, validating bounds."""
        if offset < 0 or offset >= self.code_len:
            raise IndexError(
                f"bytecode offset {offset} out of range [0, {self.code_len})"
            )
        word_idx = offset >> 1
        byte_idx = word_idx >> 2
        if byte_idx >= len(self.bitmap):
            raise IndexError(
                f"bitmap byte index {byte_idx} out of range [0, {len(self.bitmap)})"
            )
        shift = (word_idx & 3) << 1
        self.bitmap[byte_idx] = (self.bitmap[byte_idx] & ~(0x3 << shift)) | (
            (action & 0x3) << shift
        )

    def to_bytes(self) -> bytes:
        """Return an immutable ``bytes`` copy of the bitmap."""
        return bytes(self.bitmap)

    def offsets_with_action(self, min_action: int) -> frozenset[int]:
        """Return all 2-byte aligned offsets whose action is ``>= min_action``."""
        return frozenset(
            offset
            for offset in range(0, self.code_len, 2)
            if self.get(offset) >= min_action
        )

    def rmw_commit_offsets(self) -> frozenset[int]:
        """Return offsets marked ``ACTION_RMW_COMMIT``."""
        return self.offsets_with_action(ACTION_RMW_COMMIT)

    def shared_preempt_offsets(self) -> frozenset[int]:
        """Return offsets marked at least ``ACTION_SHARED_PREEMPT``."""
        return self.offsets_with_action(ACTION_SHARED_PREEMPT)

    def mem_trace_offsets(self) -> frozenset[int]:
        """Return offsets marked at least ``ACTION_MEM_TRACE``."""
        return self.offsets_with_action(ACTION_MEM_TRACE)


def _resolve_arg(
    opname: str,
    raw_arg: int | None,
    eff_ver: tuple[int, int],
    consts: tuple[Any, ...],
    names: tuple[str, ...],
    varnames: tuple[str, ...],
    localsplus: list[str],
) -> tuple[Any, str]:
    """Resolve ``argval`` and ``argrepr`` for non-jump instructions."""
    if raw_arg is None:
        return None, ""
    if opname in ("LOAD_CONST", "RETURN_CONST"):
        if 0 <= raw_arg < len(consts):
            val = consts[raw_arg]
            return val, repr(val)
        return raw_arg, repr(raw_arg)
    if opname == "LOAD_SMALL_INT":
        return raw_arg, repr(raw_arg)
    if opname == "LOAD_GLOBAL":
        idx = (raw_arg >> 1) if eff_ver >= (3, 11) else raw_arg
        val = names[idx] if 0 <= idx < len(names) else raw_arg
        return val, str(val)
    if opname == "LOAD_ATTR":
        idx = (raw_arg >> 1) if eff_ver >= (3, 12) else raw_arg
        val = names[idx] if 0 <= idx < len(names) else raw_arg
        return val, str(val)
    if opname in ("LOAD_SUPER_ATTR", "LOAD_ZERO_SUPER_ATTR"):
        idx = (raw_arg >> 2) if eff_ver >= (3, 12) else raw_arg
        val = names[idx] if 0 <= idx < len(names) else raw_arg
        return val, str(val)
    if opname in _NAME_DIRECT_OPNAMES:
        val = names[raw_arg] if 0 <= raw_arg < len(names) else raw_arg
        return val, str(val)
    if opname in _FAST_OPNAMES:
        table = localsplus if eff_ver >= (3, 11) else varnames
        val = table[raw_arg] if 0 <= raw_arg < len(table) else raw_arg
        return val, str(val)
    if opname in _FAST_PAIR_OPNAMES:
        table = localsplus if eff_ver >= (3, 11) else varnames
        idx1 = raw_arg >> 4
        idx2 = raw_arg & 0xF
        if 0 <= idx1 < len(table) and 0 <= idx2 < len(table):
            pair = (table[idx1], table[idx2])
            return pair, f"{pair[0]}, {pair[1]}"
        return raw_arg, repr(raw_arg)
    if opname in _DEREF_OPNAMES:
        val = localsplus[raw_arg] if 0 <= raw_arg < len(localsplus) else raw_arg
        return val, str(val)
    if opname == "COMPARE_OP":
        if eff_ver >= (3, 13):
            cmp_idx = raw_arg >> 5
        elif eff_ver >= (3, 12):
            cmp_idx = raw_arg >> 4
        else:
            cmp_idx = raw_arg
        if 0 <= cmp_idx < len(dis.cmp_op):
            val = dis.cmp_op[cmp_idx]
            return val, str(val)
        return raw_arg, repr(raw_arg)
    return raw_arg, repr(raw_arg)


def decode_co_code(
    code_or_bytes: types.CodeType | bytes | bytearray,
    *,
    opmap: dict[str, int] | None = None,
    opname_table: Sequence[str] | None = None,
    have_argument: int | None = None,
    hasjrel: set[int] | frozenset[int] | None = None,
    hasjabs: set[int] | frozenset[int] | None = None,
    co_consts: tuple[Any, ...] | None = None,
    co_names: tuple[str, ...] | None = None,
    co_varnames: tuple[str, ...] | None = None,
    co_freevars: tuple[str, ...] | None = None,
    co_cellvars: tuple[str, ...] | None = None,
    py_version: tuple[int, int] | None = None,
) -> list[DecodedInstruction]:
    """Decode ``co_code`` or raw bytecode by skipping ``CACHE=0`` words."""
    if isinstance(code_or_bytes, types.CodeType):
        raw: bytes | bytearray | memoryview = code_or_bytes.co_code
        consts = code_or_bytes.co_consts if co_consts is None else co_consts
        names = code_or_bytes.co_names if co_names is None else co_names
        varnames = code_or_bytes.co_varnames if co_varnames is None else co_varnames
        freevars = code_or_bytes.co_freevars if co_freevars is None else co_freevars
        cellvars = code_or_bytes.co_cellvars if co_cellvars is None else co_cellvars
    elif isinstance(code_or_bytes, (bytes, bytearray, memoryview)):
        raw = code_or_bytes
        consts = () if co_consts is None else co_consts
        names = () if co_names is None else co_names
        varnames = () if co_varnames is None else co_varnames
        freevars = () if co_freevars is None else co_freevars
        cellvars = () if co_cellvars is None else co_cellvars
    else:
        raise TypeError(
            f"expected CodeType, bytes, or bytearray, got {type(code_or_bytes).__name__}"
        )

    eff_opmap = dis.opmap if opmap is None else opmap
    rev_opmap: dict[int, str] | None = None
    if opname_table is not None:
        eff_opname: Sequence[str] = opname_table
    elif opmap is not None:
        rev_opmap = {code: name for name, code in opmap.items()}
        eff_opname = ()
    else:
        eff_opname = dis.opname

    if opmap is None and opname_table is not None:
        try:
            extended_arg_op = list(opname_table).index("EXTENDED_ARG")
        except ValueError:
            extended_arg_op = dis.EXTENDED_ARG
    else:
        extended_arg_op = eff_opmap.get("EXTENDED_ARG", dis.EXTENDED_ARG)

    eff_have_arg = dis.HAVE_ARGUMENT if have_argument is None else have_argument
    eff_hasjrel = dis.hasjrel if hasjrel is None else hasjrel
    eff_hasjabs = dis.hasjabs if hasjabs is None else hasjabs
    eff_ver = sys.version_info[:2] if py_version is None else py_version

    if eff_ver >= (3, 11):
        localsplus = (
            list(varnames)
            + [v for v in cellvars if v not in varnames]
            + list(freevars)
        )
    else:
        localsplus = list(cellvars) + list(freevars)

    out: list[DecodedInstruction] = []
    n = len(raw)
    i = 0
    ext_arg = 0
    ext_start: int | None = None

    while i + 1 < n:
        op = raw[i]
        arg_byte = raw[i + 1]
        if op == 0:
            i += 2
            continue
        if op == extended_arg_op:
            if ext_start is None:
                ext_start = i
            ext_arg = (ext_arg | arg_byte) << 8
            i += 2
            continue

        start_offset = i if ext_start is None else ext_start
        raw_arg: int | None = (ext_arg | arg_byte) if op >= eff_have_arg else None
        ext_arg = 0
        ext_start = None

        if rev_opmap is not None:
            opname = rev_opmap.get(op, f"<{op}>")
        elif 0 <= op < len(eff_opname):
            opname = eff_opname[op]
        else:
            opname = f"<{op}>"

        j = i + 2
        cache_words = 0
        while j + 1 < n and raw[j] == 0:
            cache_words += 1
            j += 2
        next_offset = j

        is_jump = False
        jump_target: int | None = None
        if op in eff_hasjrel and raw_arg is not None:
            is_jump = True
            if "BACKWARD" in opname or opname in _BACKWARD_JUMP_EXACT:
                jump_target = next_offset - raw_arg * 2
            else:
                jump_target = next_offset + raw_arg * 2
            argval: Any = jump_target
            argrepr = f"to {jump_target}"
        elif op in eff_hasjabs and raw_arg is not None:
            is_jump = True
            jump_target = raw_arg * 2
            argval = jump_target
            argrepr = f"to {jump_target}"
        else:
            argval, argrepr = _resolve_arg(
                opname,
                raw_arg,
                eff_ver,
                consts,
                names,
                varnames,
                localsplus,
            )

        out.append(
            DecodedInstruction(
                offset=i,
                start_offset=start_offset,
                opcode=op,
                opname=opname,
                arg=raw_arg,
                argval=argval,
                argrepr=argrepr,
                is_jump=is_jump,
                jump_target=jump_target,
                cache_words=cache_words,
                next_offset=next_offset,
            )
        )
        i = next_offset

    return out


def decode_exception_table(
    code_or_bytes: types.CodeType | bytes | bytearray,
) -> list[ExceptionTableEntry]:
    """Decode CPython 3.11+ ``co_exceptiontable`` 6-bit big-endian varint entries."""
    if isinstance(code_or_bytes, types.CodeType):
        raw = getattr(code_or_bytes, "co_exceptiontable", b"")
    elif isinstance(code_or_bytes, (bytes, bytearray, memoryview)):
        raw = code_or_bytes
    else:
        raise TypeError(
            f"expected CodeType, bytes, or bytearray, got {type(code_or_bytes).__name__}"
        )

    n = len(raw)
    if n == 0:
        return []

    entries: list[ExceptionTableEntry] = []
    pos = 0

    def _read_varint() -> int | None:
        nonlocal pos
        if pos >= n:
            return None
        b = raw[pos]
        pos += 1
        val = b & 0x3F
        while b & 0x40:
            if pos >= n:
                return None
            b = raw[pos]
            pos += 1
            val = (val << 6) | (b & 0x3F)
        return val

    while pos < n:
        if (raw[pos] & 0x80) == 0:
            # Tolerate synthetic inputs without entry-start bit, or break on corrupt tail
            pass
        start_w = _read_varint()
        if start_w is None:
            break
        size_w = _read_varint()
        if size_w is None:
            break
        target_w = _read_varint()
        if target_w is None:
            break
        dl = _read_varint()
        if dl is None:
            break
        entries.append(
            ExceptionTableEntry(
                start=start_w * 2,
                end=(start_w + size_w) * 2,
                target=target_w * 2,
                depth=dl >> 1,
                lasti=bool(dl & 1),
            )
        )

    return entries


def decode_pyc_bytes(data: bytes) -> types.CodeType:
    """Validate a ``.pyc`` payload (>=16-byte header) and unmarshal its ``CodeType``."""
    if not isinstance(data, (bytes, bytearray, memoryview)):
        raise TypeError(f"expected bytes-like object, got {type(data).__name__}")
    if len(data) < 16:
        raise ValueError(f"pyc data too short ({len(data)} bytes); expected >= 16")
    obj = marshal.loads(data[16:])
    if not isinstance(obj, types.CodeType):
        raise TypeError(
            f"expected CodeType in pyc payload, got {type(obj).__name__}"
        )
    return obj


def decode_pyc_file(path: str | Path) -> types.CodeType:
    """Read a ``.pyc`` file from disk and unmarshal its root ``CodeType``."""
    return decode_pyc_bytes(Path(path).read_bytes())


def iter_code_objects(code: types.CodeType) -> Iterator[types.CodeType]:
    """Yield ``code`` and recursively all nested ``CodeType`` constants."""
    yield code
    for const in code.co_consts:
        if isinstance(const, types.CodeType):
            yield from iter_code_objects(const)


def _set_min_action(bmp: CodeActionBitmap, offset: int, action: int) -> None:
    if action > bmp.get(offset):
        bmp.set(offset, action)


def build_action_bitmap(
    code: types.CodeType,
    *,
    shared_offsets: Iterable[int] | None = None,
    mem_offsets: Iterable[int] | None = None,
    rmw_commit_offsets: Iterable[int] | None = None,
) -> CodeActionBitmap:
    """Build a compact 2-bit action bitmap for ``code``.

    When all three offset iterables are ``None``, instructions are classified
    automatically via ``decode_co_code(code)``. Explicit iterables are applied
    with priority ``ACTION_MEM_TRACE < ACTION_SHARED_PREEMPT < ACTION_RMW_COMMIT``.
    """
    code_len = len(code.co_code)
    bmp = CodeActionBitmap(
        code_len=code_len,
        bitmap=bytearray(((code_len // 2) + 3) // 4),
    )

    if shared_offsets is not None or mem_offsets is not None or rmw_commit_offsets is not None:
        if mem_offsets is not None:
            for offset in mem_offsets:
                _set_min_action(bmp, offset, ACTION_MEM_TRACE)
        if shared_offsets is not None:
            for offset in shared_offsets:
                _set_min_action(bmp, offset, ACTION_SHARED_PREEMPT)
        if rmw_commit_offsets is not None:
            for offset in rmw_commit_offsets:
                _set_min_action(bmp, offset, ACTION_RMW_COMMIT)
        return bmp

    seen_reads: set[tuple[str, Any]] = set()
    for instr in decode_co_code(code):
        opname = instr.opname
        if opname in _UNCONDITIONAL_TERM_OPNAMES:
            seen_reads.clear()

        is_subscr_op = opname == "BINARY_OP" and instr.arg == _NB_SUBSCR
        if opname in _MEM_TRACE_OPNAMES or is_subscr_op:
            _set_min_action(bmp, instr.offset, ACTION_MEM_TRACE)
        if opname in _SHARED_PREEMPT_OPNAMES or is_subscr_op:
            _set_min_action(bmp, instr.offset, ACTION_SHARED_PREEMPT)

        if opname in _ATTR_READ_OPNAMES:
            seen_reads.add(("attr", instr.argval))
        elif opname == "STORE_ATTR":
            key = ("attr", instr.argval)
            if key in seen_reads:
                _set_min_action(bmp, instr.offset, ACTION_RMW_COMMIT)
                seen_reads.discard(key)
        elif opname == "DELETE_ATTR":
            seen_reads.discard(("attr", instr.argval))
        elif opname in _GLOBAL_READ_OPNAMES:
            seen_reads.add(("global", instr.argval))
        elif opname in ("STORE_GLOBAL", "STORE_NAME"):
            key = ("global", instr.argval)
            if key in seen_reads:
                _set_min_action(bmp, instr.offset, ACTION_RMW_COMMIT)
                seen_reads.discard(key)
        elif opname in ("DELETE_GLOBAL", "DELETE_NAME"):
            seen_reads.discard(("global", instr.argval))
        elif opname in _DEREF_READ_OPNAMES:
            seen_reads.add(("deref", instr.argval))
        elif opname == "STORE_DEREF":
            key = ("deref", instr.argval)
            if key in seen_reads:
                _set_min_action(bmp, instr.offset, ACTION_RMW_COMMIT)
                seen_reads.discard(key)
        elif opname == "DELETE_DEREF":
            seen_reads.discard(("deref", instr.argval))

    return bmp
