"""Binary codec and bounded always-on recorder for rewind-capsule/v2.

PYTEST_DONT_REWRITE
"""

from __future__ import annotations

import collections
from dataclasses import dataclass, field
from enum import IntEnum
import hashlib
import itertools
import json
import locale as _locale
import os
from pathlib import Path
import re
import struct
import sys
import traceback
from typing import Any, Iterable

from . import _orig

CAPSULE_V2_MAGIC: bytes = b"RWCAP002"
CAPSULE_V2_VERSION: int = 2
CAPSULE_V2_SCHEMA_VERSION: str = "rewind-capsule/v2"

SLAB_TAG_SITE_TABLE: int = 6
SLAB_TAG_WIRE_FLAGS: int = 7
SLAB_TAG_WIRE_META: int = 8
SLAB_COUNT: int = 5
MAX_SLAB_COUNT: int = 8
HEADER_LEN: int = 16
FOOTER_LEN: int = 32
_WIRE_FLAG_PEEK: int = 0x01
_WIRE_FLAG_OUTCOME_SHIFT: int = 1
_WIRE_FLAG_OUTCOME_MASK: int = 0x06
_WIRE_META_FLAG_TRUNCATED: int = 0x01
VALID_WIRE_OUTCOMES: tuple[str, ...] = ("data", "eof", "would_block", "timeout")
_WIRE_OUTCOME_TO_CODE: dict[str, int] = {
    "data": 0,
    "eof": 1,
    "would_block": 2,
    "timeout": 3,
}
_WIRE_CODE_TO_OUTCOME: dict[int, str] = {v: k for k, v in _WIRE_OUTCOME_TO_CODE.items()}


def normalize_wire_outcome(raw: Any) -> str:
    """Normalize a WireFrame outcome into ('data', 'eof', 'would_block', 'timeout')."""
    if raw is None:
        return "data"
    if isinstance(raw, int) and not isinstance(raw, bool):
        if raw in _WIRE_CODE_TO_OUTCOME:
            return _WIRE_CODE_TO_OUTCOME[raw]
        raise ValueError(f"invalid WireFrame outcome code: {raw!r}")
    if isinstance(raw, str):
        key = raw.strip().lower().replace("-", "_")
        if key in ("wouldblock", "eagain", "ewouldblock", "blockingioerror"):
            return "would_block"
        if key in _WIRE_OUTCOME_TO_CODE:
            return key
    raise ValueError(f"invalid WireFrame outcome: {raw!r}")

_MASK32: int = 0xFFFF_FFFF
_MASK64: int = 0xFFFF_FFFF_FFFF_FFFF

_HEADER_STRUCT = struct.Struct("<II")
_SLAB_HDR_STRUCT = struct.Struct("<BI")
_U32_STRUCT = struct.Struct("<I")
_U64_STRUCT = struct.Struct("<Q")
_I64_STRUCT = struct.Struct("<q")
_SYNC_ENTRY_STRUCT = struct.Struct("<QQBQI")
_CLOCK_RNG_ENTRY_STRUCT = struct.Struct("<QQBIQq")
_WIRE_FRAME_HDR_STRUCT = struct.Struct("<QBBQ")
_WIRE_META_STRUCT = struct.Struct("<BQ")
_TMP_FILE_COUNTER = itertools.count()


class SyncOpKind(IntEnum):
    LOCK = 1
    UNLOCK = 2
    PARK = 3
    UNPARK = 4
    VOLATILE_READ = 5
    VOLATILE_WRITE = 6
    ATOMIC_RMW = 7
    TASK_SUBMIT = 8
    TASK_RUN = 9
    AWAIT = 10


class ClockRngKind(IntEnum):
    SYSTEM_CLOCK = 1
    NANO_TIME = 2
    UNSEEDED_RNG = 3
    SECURE_RANDOM = 4
    UUID = 5
    HASH_SALT = 6


class WireProtocol(IntEnum):
    TCP = 1
    HTTP = 2
    GRPC = 3
    JDBC = 4
    DB_API2 = 5


class WireDirection(IntEnum):
    INBOUND = 1
    OUTBOUND = 2


def _validate_site_id(value: Any, *, field_name: str = "site_id") -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"{field_name} must be an unsigned 32-bit integer, got {value!r}")
    if value < 0 or value > _MASK32:
        raise ValueError(f"{field_name} out of 32-bit unsigned range (0..{_MASK32}): {value}")
    return value


def _validate_site_table(site_table: Any) -> dict[int, str]:
    if not isinstance(site_table, dict):
        raise ValueError(f"site_table must be a dict, got {type(site_table).__name__}")
    out: dict[int, str] = {}
    for raw_sid, symbol in site_table.items():
        sid = _validate_site_id(raw_sid, field_name="site_table key")
        if sid in out:
            raise ValueError(f"duplicate site_id {sid} in site_table")
        out[sid] = str(symbol)
    return out


@dataclass
class SyncRingEntry:
    thread_id: int = 0
    lamport_clock: int = 0
    op_kind: SyncOpKind = SyncOpKind.LOCK
    resource_id: int = 0
    site_id: int = 0

    def __post_init__(self) -> None:
        self.site_id = _validate_site_id(self.site_id, field_name="SyncRingEntry.site_id")


@dataclass
class EntropyHeader:
    master_entropy_seed: int = 0
    salt32l: int | None = None
    python_hash_seed: int | None = None
    virtual_clock_epoch_ns: int = 0
    timezone: str = "UTC"
    locale: str = "C"


@dataclass
class ClockRngEntry:
    seq: int = 0
    thread_id: int = 0
    kind: ClockRngKind = ClockRngKind.SYSTEM_CLOCK
    site_id: int = 0
    value_u64: int = 0
    value_i64: int = 0

    def __post_init__(self) -> None:
        self.site_id = _validate_site_id(self.site_id, field_name="ClockRngEntry.site_id")


@dataclass
class WireFrame:
    conn_id: int = 0
    protocol: WireProtocol = WireProtocol.TCP
    direction: WireDirection = WireDirection.INBOUND
    seq: int = 0
    payload_bytes: bytes = b""
    peek: bool = False
    outcome: str = "data"

    def __post_init__(self) -> None:
        self.outcome = normalize_wire_outcome(self.outcome)
        if self.outcome != "data" and self.payload_bytes:
            raise ValueError(
                f"WireFrame with outcome={self.outcome!r} must have empty payload_bytes, got {len(self.payload_bytes)} bytes"
            )


def validate_wire_byte_list(raw: Any, *, field_name: str = "payloadBytes") -> bytes:
    """Validate and decode a byte sequence (bytes-like or list of ints in 0..255)."""
    if isinstance(raw, (bytes, bytearray, memoryview)):
        return bytes(raw)
    if not isinstance(raw, (list, tuple)):
        raise ValueError(
            f"{field_name} must be a list of byte integers in 0..255, got {type(raw).__name__}"
        )
    out = bytearray()
    for elem in raw:
        if isinstance(elem, bool) or not isinstance(elem, int):
            raise ValueError(
                f"{field_name} elements must be integers in 0..255, got {type(elem).__name__}"
            )
        if elem < 0 or elem > 255:
            raise ValueError(f"{field_name} byte out of range (0..255): {elem}")
        out.append(elem)
    return bytes(out)


@dataclass
class EnvFileTable:
    env_vars: dict[str, str] = field(default_factory=dict)
    sys_props: dict[str, str] = field(default_factory=dict)
    workspace_files_read: list[str] = field(default_factory=list)
    worker_prefix_tests: list[str] = field(default_factory=list)

    def deduplicate_files(self) -> None:
        """Sort and deduplicate workspace_files_read while preserving worker_prefix_tests order."""
        self.workspace_files_read = sorted(set(self.workspace_files_read))


@dataclass
class SampledThread:
    thread_id: int = 0
    name: str = ""
    state: str = ""
    stack_frames: list[str] = field(default_factory=list)


@dataclass
class FailureAnchor:
    target_id: str = ""
    exception_class: str = ""
    message: str = ""
    stack_frames: list[str] = field(default_factory=list)
    frozen_before_teardown: bool = False
    sampled_threads: list[SampledThread] = field(default_factory=list)


_SURROGATE_PREFIX: str = "__rewind_surrogate_v1__:"
_SURROGATE_RE = re.compile(f"[{chr(0xD800)}-{chr(0xDFFF)}]")


def escape_surrogate_str(value: str) -> str:
    """Deterministically and reversibly escape lone UTF-16 surrogates for valid UTF-8 encoding."""
    if not value:
        return value
    if not value.startswith(_SURROGATE_PREFIX) and _SURROGATE_RE.search(value) is None:
        return value
    out: list[str] = [_SURROGATE_PREFIX]
    for ch in value:
        code = ord(ch)
        if ch == "\\":
            out.append("\\\\")
        elif 0xD800 <= code <= 0xDFFF:
            out.append(f"\\u{code:04x}")
        else:
            out.append(ch)
    return "".join(out)


def unescape_surrogate_str(value: str) -> str:
    """Reverse :func:`escape_surrogate_str` losslessly."""
    if not value.startswith(_SURROGATE_PREFIX):
        return value
    body = value[len(_SURROGATE_PREFIX) :]
    out: list[str] = []
    idx = 0
    n = len(body)
    while idx < n:
        ch = body[idx]
        if ch == "\\" and idx + 1 < n:
            nxt = body[idx + 1]
            if nxt == "\\":
                out.append("\\")
                idx += 2
                continue
            if nxt == "u" and idx + 6 <= n:
                hex_part = body[idx + 2 : idx + 6]
                try:
                    cp = int(hex_part, 16)
                except ValueError:
                    cp = -1
                if 0xD800 <= cp <= 0xDFFF:
                    out.append(chr(cp))
                    idx += 6
                    continue
        out.append(ch)
        idx += 1
    return "".join(out)


def _write_u32(buf: bytearray, length: int) -> None:
    if length < 0 or length > _MASK32:
        raise ValueError(f"capsule-v2 u32 length out of range: {length}")
    buf.extend(_U32_STRUCT.pack(length))


def _write_bytes(buf: bytearray, raw: bytes) -> None:
    _write_u32(buf, len(raw))
    buf.extend(raw)


def _write_str(buf: bytearray, s: str) -> None:
    _write_bytes(buf, escape_surrogate_str(s).encode("utf-8"))


def _write_str_slice(buf: bytearray, items: Iterable[str]) -> None:
    seq = list(items)
    _write_u32(buf, len(seq))
    for item in seq:
        _write_str(buf, item)


def _write_btree_map(buf: bytearray, mapping: dict[str, str]) -> None:
    _write_u32(buf, len(mapping))
    encoded_items = [
        (
            escape_surrogate_str(k).encode("utf-8"),
            escape_surrogate_str(v).encode("utf-8"),
        )
        for k, v in mapping.items()
    ]
    encoded_items.sort(key=lambda kv: kv[0])
    for ek_bytes, ev_bytes in encoded_items:
        _write_bytes(buf, ek_bytes)
        _write_bytes(buf, ev_bytes)


def _write_slab(out: bytearray, tag: int, payload: bytes | bytearray) -> None:
    out.extend(_SLAB_HDR_STRUCT.pack(tag, len(payload)))
    out.extend(payload)


class _BinaryReader:
    """Bounds-checked little-endian cursor for capsule-v2 binary payloads."""

    __slots__ = ("_buf", "_pos")

    def __init__(self, buf: bytes | memoryview) -> None:
        self._buf = memoryview(buf)
        self._pos = 0

    def remaining(self) -> int:
        return max(0, len(self._buf) - self._pos)

    def check_count(self, count: int, min_elem_bytes: int, label: str) -> None:
        if count < 0:
            raise ValueError(f"{label} negative count: {count}")
        if count * min_elem_bytes > self.remaining():
            raise ValueError(
                f"{label} count {count} exceeds remaining bytes ({self.remaining()})"
            )

    def read_bytes(self, length: int) -> bytes:
        if length < 0 or length > self.remaining():
            raise ValueError(
                f"unexpected EOF: needed {length} bytes, remaining {self.remaining()}"
            )
        end = self._pos + length
        chunk = bytes(self._buf[self._pos:end])
        self._pos = end
        return chunk

    def read_view(self, length: int) -> memoryview:
        if length < 0 or length > self.remaining():
            raise ValueError(
                f"unexpected EOF: needed {length} bytes, remaining {self.remaining()}"
            )
        end = self._pos + length
        view = self._buf[self._pos:end]
        self._pos = end
        return view

    def read_u8(self) -> int:
        if 1 > self.remaining():
            raise ValueError(
                f"unexpected EOF: needed 1 bytes, remaining {self.remaining()}"
            )
        val = int(self._buf[self._pos])
        self._pos += 1
        return val

    def read_bool(self) -> bool:
        val = self.read_u8()
        if val == 0:
            return False
        if val == 1:
            return True
        raise ValueError(f"invalid bool byte: {val}")

    def read_u32(self) -> int:
        return int(_U32_STRUCT.unpack(self.read_view(4))[0])

    def read_u64(self) -> int:
        return int(_U64_STRUCT.unpack(self.read_view(8))[0])

    def read_i64(self) -> int:
        return int(_I64_STRUCT.unpack(self.read_view(8))[0])

    def read_len_bytes(self) -> bytes:
        length = self.read_u32()
        return self.read_bytes(length)

    def read_string(self) -> str:
        raw = self.read_len_bytes()
        try:
            return unescape_surrogate_str(raw.decode("utf-8"))
        except UnicodeDecodeError as exc:
            raise ValueError("invalid UTF-8 string in capsule-v2") from exc

    def read_string_list(self, label: str) -> list[str]:
        count = self.read_u32()
        self.check_count(count, 4, label)
        return [self.read_string() for _ in range(count)]

    def read_btree_map(self, label: str) -> dict[str, str]:
        count = self.read_u32()
        self.check_count(count, 8, label)
        out: dict[str, str] = {}
        for _ in range(count):
            k = self.read_string()
            v = self.read_string()
            out[k] = v
        return out

    def finish(self, label: str = "payload") -> None:
        if self._pos != len(self._buf):
            trailing = len(self._buf) - self._pos
            raise ValueError(f"{label}: trailing {trailing} unparsed bytes")


def _parse_enum(enum_cls: type[IntEnum], value: int) -> IntEnum:
    try:
        return enum_cls(value)
    except ValueError as exc:
        raise ValueError(f"invalid {enum_cls.__name__} discriminant: {value}") from exc


def _decode_slab1(sr: _BinaryReader) -> list[SyncRingEntry]:
    count = sr.read_u32()
    sr.check_count(count, _SYNC_ENTRY_STRUCT.size, "sync_ring")
    entries: list[SyncRingEntry] = []
    for _ in range(count):
        thread_id, lamport_clock, op_byte, resource_id, site_id = _SYNC_ENTRY_STRUCT.unpack(
            sr.read_view(_SYNC_ENTRY_STRUCT.size)
        )
        op_kind = _parse_enum(SyncOpKind, op_byte)
        assert isinstance(op_kind, SyncOpKind)
        entries.append(
            SyncRingEntry(
                thread_id=thread_id,
                lamport_clock=lamport_clock,
                op_kind=op_kind,
                resource_id=resource_id,
                site_id=site_id,
            )
        )
    return entries


def _decode_slab2(sr: _BinaryReader) -> tuple[EntropyHeader, list[ClockRngEntry]]:
    master_entropy_seed = sr.read_u64()

    salt_tag = sr.read_u8()
    if salt_tag == 0:
        salt32l: int | None = None
    elif salt_tag == 1:
        salt32l = sr.read_i64()
    else:
        raise ValueError(f"invalid optional tag for salt32l: {salt_tag}")

    hash_seed_tag = sr.read_u8()
    if hash_seed_tag == 0:
        python_hash_seed: int | None = None
    elif hash_seed_tag == 1:
        python_hash_seed = sr.read_u32()
    else:
        raise ValueError(f"invalid optional tag for python_hash_seed: {hash_seed_tag}")

    virtual_clock_epoch_ns = sr.read_i64()
    timezone = sr.read_string()
    locale = sr.read_string()
    entropy_header = EntropyHeader(
        master_entropy_seed=master_entropy_seed,
        salt32l=salt32l,
        python_hash_seed=python_hash_seed,
        virtual_clock_epoch_ns=virtual_clock_epoch_ns,
        timezone=timezone,
        locale=locale,
    )

    count = sr.read_u32()
    sr.check_count(count, _CLOCK_RNG_ENTRY_STRUCT.size, "clock_rng_entries")
    entries: list[ClockRngEntry] = []
    for _ in range(count):
        seq, thread_id, kind_byte, site_id, value_u64, value_i64 = (
            _CLOCK_RNG_ENTRY_STRUCT.unpack(sr.read_view(_CLOCK_RNG_ENTRY_STRUCT.size))
        )
        kind = _parse_enum(ClockRngKind, kind_byte)
        assert isinstance(kind, ClockRngKind)
        entries.append(
            ClockRngEntry(
                seq=seq,
                thread_id=thread_id,
                kind=kind,
                site_id=site_id,
                value_u64=value_u64,
                value_i64=value_i64,
            )
        )
    return entropy_header, entries


def _decode_slab3(sr: _BinaryReader) -> list[WireFrame]:
    count = sr.read_u32()
    sr.check_count(count, _WIRE_FRAME_HDR_STRUCT.size + 4, "wire_frames")
    frames: list[WireFrame] = []
    for _ in range(count):
        conn_id, proto_byte, dir_byte, seq = _WIRE_FRAME_HDR_STRUCT.unpack(
            sr.read_view(_WIRE_FRAME_HDR_STRUCT.size)
        )
        protocol = _parse_enum(WireProtocol, proto_byte)
        direction = _parse_enum(WireDirection, dir_byte)
        assert isinstance(protocol, WireProtocol)
        assert isinstance(direction, WireDirection)
        payload_bytes = sr.read_len_bytes()
        frames.append(
            WireFrame(
                conn_id=conn_id,
                protocol=protocol,
                direction=direction,
                seq=seq,
                payload_bytes=payload_bytes,
            )
        )
    return frames


def _decode_slab4(sr: _BinaryReader) -> EnvFileTable:
    env_vars = sr.read_btree_map("env_vars")
    sys_props = sr.read_btree_map("sys_props")
    workspace_files_read = sr.read_string_list("workspace_files_read")
    worker_prefix_tests = sr.read_string_list("worker_prefix_tests")
    return EnvFileTable(
        env_vars=env_vars,
        sys_props=sys_props,
        workspace_files_read=workspace_files_read,
        worker_prefix_tests=worker_prefix_tests,
    )


def _decode_slab5(sr: _BinaryReader) -> FailureAnchor:
    target_id = sr.read_string()
    exception_class = sr.read_string()
    message = sr.read_string()
    stack_frames = sr.read_string_list("stack_frames")
    frozen_before_teardown = sr.read_bool()
    thread_count = sr.read_u32()
    sr.check_count(thread_count, 20, "sampled_threads")
    sampled_threads: list[SampledThread] = []
    for _ in range(thread_count):
        thread_id = sr.read_u64()
        name = sr.read_string()
        state = sr.read_string()
        thread_frames = sr.read_string_list("sampled_thread.stack_frames")
        sampled_threads.append(
            SampledThread(
                thread_id=thread_id,
                name=name,
                state=state,
                stack_frames=thread_frames,
            )
        )
    return FailureAnchor(
        target_id=target_id,
        exception_class=exception_class,
        message=message,
        stack_frames=stack_frames,
        frozen_before_teardown=frozen_before_teardown,
        sampled_threads=sampled_threads,
    )


def _decode_slab6(sr: _BinaryReader) -> dict[int, str]:
    count = sr.read_u32()
    sr.check_count(count, 8, "site_table")
    out: dict[int, str] = {}
    for _ in range(count):
        site_id = sr.read_u32()
        symbol = sr.read_string()
        if site_id in out:
            raise ValueError(f"duplicate site_id {site_id} in site_table slab")
        out[site_id] = symbol
    return out


def _decode_slab7(sr: _BinaryReader) -> list[int]:
    count = sr.read_u32()
    sr.check_count(count, 1, "wire_frame_flags")
    flags: list[int] = []
    for _ in range(count):
        b = sr.read_u8()
        if b & ~(_WIRE_FLAG_PEEK | _WIRE_FLAG_OUTCOME_MASK):
            raise ValueError(f"invalid wire frame flags byte: {b}")
        flags.append(b)
    return flags


def _decode_slab8(sr: _BinaryReader) -> tuple[bool, int]:
    flags_b, dropped = _WIRE_META_STRUCT.unpack(sr.read_view(_WIRE_META_STRUCT.size))
    if flags_b & ~_WIRE_META_FLAG_TRUNCATED:
        raise ValueError(f"invalid wire meta flags byte: {flags_b}")
    truncated = bool(flags_b & _WIRE_META_FLAG_TRUNCATED) or dropped > 0
    return truncated, int(dropped)


@dataclass
class CapsuleV2:
    sync_ring: list[SyncRingEntry] = field(default_factory=list)
    entropy_header: EntropyHeader = field(default_factory=EntropyHeader)
    clock_rng_entries: list[ClockRngEntry] = field(default_factory=list)
    wire_frames: list[WireFrame] = field(default_factory=list)
    env_file_table: EnvFileTable = field(default_factory=EnvFileTable)
    failure_anchor: FailureAnchor = field(default_factory=FailureAnchor)
    site_table: dict[int, str] = field(default_factory=dict)
    wire_frames_truncated: bool = False
    wire_frames_dropped: int = 0

    def __post_init__(self) -> None:
        if isinstance(self.wire_frames_dropped, bool) or not isinstance(self.wire_frames_dropped, int):
            raise ValueError(
                f"wire_frames_dropped must be a non-negative integer, got {type(self.wire_frames_dropped).__name__}"
            )
        if self.wire_frames_dropped < 0:
            raise ValueError(
                f"wire_frames_dropped must be non-negative, got {self.wire_frames_dropped}"
            )
        if self.wire_frames_dropped > 0:
            self.wire_frames_truncated = True
        else:
            self.wire_frames_truncated = bool(self.wire_frames_truncated)
        for entry in self.sync_ring:
            _validate_site_id(entry.site_id, field_name="SyncRingEntry.site_id")
        for c_entry in self.clock_rng_entries:
            _validate_site_id(c_entry.site_id, field_name="ClockRngEntry.site_id")
        self.site_table = _validate_site_table(self.site_table)

    def resolve_site(self, site_id: int) -> str | None:
        return self.site_table.get(site_id)

    def encode_binary(self) -> bytes:
        has_wire_flags = any(
            bool(frame.peek) or normalize_wire_outcome(getattr(frame, "outcome", "data")) != "data"
            for frame in self.wire_frames
        )
        has_wire_truncation = bool(self.wire_frames_truncated or self.wire_frames_dropped > 0)
        slab_count = (
            SLAB_COUNT
            + (1 if self.site_table else 0)
            + (1 if has_wire_flags else 0)
            + (1 if has_wire_truncation else 0)
        )
        out = bytearray()
        out.extend(CAPSULE_V2_MAGIC)
        out.extend(_HEADER_STRUCT.pack(CAPSULE_V2_VERSION, slab_count))

        # Slab 1: SyncRing
        s1 = bytearray()
        _write_u32(s1, len(self.sync_ring))
        for entry in self.sync_ring:
            s1.extend(
                _SYNC_ENTRY_STRUCT.pack(
                    entry.thread_id & _MASK64,
                    entry.lamport_clock & _MASK64,
                    int(SyncOpKind(entry.op_kind)),
                    entry.resource_id & _MASK64,
                    _validate_site_id(entry.site_id, field_name="SyncRingEntry.site_id"),
                )
            )
        _write_slab(out, 1, s1)

        # Slab 2: EntropyHeader + ClockRngEntry
        s2 = bytearray()
        eh = self.entropy_header
        s2.extend(_U64_STRUCT.pack(eh.master_entropy_seed & _MASK64))
        if eh.salt32l is None:
            s2.append(0)
        else:
            s2.append(1)
            s2.extend(_I64_STRUCT.pack(int(eh.salt32l)))
        if eh.python_hash_seed is None:
            s2.append(0)
        else:
            s2.append(1)
            s2.extend(_U32_STRUCT.pack(int(eh.python_hash_seed) & _MASK32))
        s2.extend(_I64_STRUCT.pack(int(eh.virtual_clock_epoch_ns)))
        _write_str(s2, eh.timezone)
        _write_str(s2, eh.locale)
        _write_u32(s2, len(self.clock_rng_entries))
        for c_entry in self.clock_rng_entries:
            s2.extend(
                _CLOCK_RNG_ENTRY_STRUCT.pack(
                    c_entry.seq & _MASK64,
                    c_entry.thread_id & _MASK64,
                    int(ClockRngKind(c_entry.kind)),
                    _validate_site_id(c_entry.site_id, field_name="ClockRngEntry.site_id"),
                    c_entry.value_u64 & _MASK64,
                    int(c_entry.value_i64),
                )
            )
        _write_slab(out, 2, s2)

        # Slab 3: WireFrame
        s3 = bytearray()
        _write_u32(s3, len(self.wire_frames))
        for frame in self.wire_frames:
            s3.extend(
                _WIRE_FRAME_HDR_STRUCT.pack(
                    frame.conn_id & _MASK64,
                    int(WireProtocol(frame.protocol)),
                    int(WireDirection(frame.direction)),
                    frame.seq & _MASK64,
                )
            )
            _write_bytes(s3, bytes(frame.payload_bytes))
        _write_slab(out, 3, s3)

        # Slab 4: EnvFileTable
        s4 = bytearray()
        _write_btree_map(s4, self.env_file_table.env_vars)
        _write_btree_map(s4, self.env_file_table.sys_props)
        _write_str_slice(s4, self.env_file_table.workspace_files_read)
        _write_str_slice(s4, self.env_file_table.worker_prefix_tests)
        _write_slab(out, 4, s4)

        # Slab 5: FailureAnchor
        s5 = bytearray()
        fa = self.failure_anchor
        _write_str(s5, fa.target_id)
        _write_str(s5, fa.exception_class)
        _write_str(s5, fa.message)
        _write_str_slice(s5, fa.stack_frames)
        s5.append(1 if fa.frozen_before_teardown else 0)
        _write_u32(s5, len(fa.sampled_threads))
        for thread in fa.sampled_threads:
            s5.extend(_U64_STRUCT.pack(thread.thread_id & _MASK64))
            _write_str(s5, thread.name)
            _write_str(s5, thread.state)
            _write_str_slice(s5, thread.stack_frames)
        _write_slab(out, 5, s5)

        # Slab 6 (optional): SiteTable
        if self.site_table:
            validated_sites = _validate_site_table(self.site_table)
            s6 = bytearray()
            _write_u32(s6, len(validated_sites))
            for site_id, symbol in sorted(validated_sites.items(), key=lambda kv: kv[0]):
                s6.extend(_U32_STRUCT.pack(site_id))
                _write_str(s6, symbol)
            _write_slab(out, SLAB_TAG_SITE_TABLE, s6)

        # Slab 7 (optional): WireFrameFlags
        if has_wire_flags:
            s7 = bytearray()
            _write_u32(s7, len(self.wire_frames))
            for frame in self.wire_frames:
                outcome_code = _WIRE_OUTCOME_TO_CODE[
                    normalize_wire_outcome(getattr(frame, "outcome", "data"))
                ]
                flag_byte = (_WIRE_FLAG_PEEK if frame.peek else 0) | (
                    outcome_code << _WIRE_FLAG_OUTCOME_SHIFT
                )
                s7.append(flag_byte)
            _write_slab(out, SLAB_TAG_WIRE_FLAGS, s7)

        # Slab 8 (optional): WireFrameCaptureMeta (incomplete/evicted capture marker)
        if has_wire_truncation:
            s8 = bytearray()
            meta_flags = _WIRE_META_FLAG_TRUNCATED if (self.wire_frames_truncated or self.wire_frames_dropped > 0) else 0
            s8.extend(_WIRE_META_STRUCT.pack(meta_flags, int(self.wire_frames_dropped) & _MASK64))
            _write_slab(out, SLAB_TAG_WIRE_META, s8)

        out.extend(hashlib.sha256(out).digest())
        return bytes(out)

    @classmethod
    def decode_binary(cls, data: bytes) -> CapsuleV2:
        mv = memoryview(data)
        if len(mv) < HEADER_LEN + FOOTER_LEN:
            raise ValueError(
                f"capsule-v2 buffer too short: {len(mv)} bytes (minimum {HEADER_LEN + FOOTER_LEN})"
            )
        if bytes(mv[:8]) != CAPSULE_V2_MAGIC:
            raise ValueError("invalid capsule-v2 magic header")

        version, slab_count = _HEADER_STRUCT.unpack(mv[8:16])
        if version != CAPSULE_V2_VERSION:
            raise ValueError(
                f"unsupported capsule-v2 version: {version} (expected {CAPSULE_V2_VERSION})"
            )
        if slab_count < SLAB_COUNT or slab_count > MAX_SLAB_COUNT:
            raise ValueError(
                f"invalid capsule-v2 slab count: {slab_count} (expected {SLAB_COUNT}..{MAX_SLAB_COUNT})"
            )

        body_len = len(mv) - FOOTER_LEN
        body = mv[:body_len]
        footer = bytes(mv[body_len:])
        if hashlib.sha256(body).digest() != footer:
            raise ValueError("capsule-v2 SHA-256 footer mismatch")

        reader = _BinaryReader(body[HEADER_LEN:])
        seen = [False] * MAX_SLAB_COUNT

        sync_ring: list[SyncRingEntry] | None = None
        entropy_and_clocks: tuple[EntropyHeader, list[ClockRngEntry]] | None = None
        wire_frames: list[WireFrame] | None = None
        env_file_table: EnvFileTable | None = None
        failure_anchor: FailureAnchor | None = None
        site_table: dict[int, str] | None = None
        wire_frame_flags: list[int] | None = None
        wire_frames_truncated = False
        wire_frames_dropped = 0

        for _ in range(slab_count):
            tag = reader.read_u8()
            payload_len = reader.read_u32()
            payload = reader.read_view(payload_len)

            if tag < 1 or tag > MAX_SLAB_COUNT:
                raise ValueError(f"unknown capsule-v2 slab tag: {tag}")
            idx = tag - 1
            if seen[idx]:
                raise ValueError(f"duplicate capsule-v2 slab tag: {tag}")
            seen[idx] = True

            sr = _BinaryReader(payload)
            if tag == 1:
                sync_ring = _decode_slab1(sr)
            elif tag == 2:
                entropy_and_clocks = _decode_slab2(sr)
            elif tag == 3:
                wire_frames = _decode_slab3(sr)
            elif tag == 4:
                env_file_table = _decode_slab4(sr)
            elif tag == 5:
                failure_anchor = _decode_slab5(sr)
            elif tag == SLAB_TAG_SITE_TABLE:
                site_table = _decode_slab6(sr)
            elif tag == SLAB_TAG_WIRE_FLAGS:
                wire_frame_flags = _decode_slab7(sr)
            elif tag == SLAB_TAG_WIRE_META:
                wire_frames_truncated, wire_frames_dropped = _decode_slab8(sr)
            sr.finish(f"slab {tag}")

        reader.finish("capsule-v2 body")

        if (
            sync_ring is None
            or entropy_and_clocks is None
            or wire_frames is None
            or env_file_table is None
            or failure_anchor is None
        ):
            raise ValueError("missing required capsule-v2 slab")

        if wire_frame_flags is not None:
            if len(wire_frame_flags) != len(wire_frames):
                raise ValueError(
                    f"wire_frame_flags count ({len(wire_frame_flags)}) does not match wire_frames count ({len(wire_frames)})"
                )
            for frame, flag in zip(wire_frames, wire_frame_flags):
                frame.peek = bool(flag & _WIRE_FLAG_PEEK)
                outcome_code = (flag & _WIRE_FLAG_OUTCOME_MASK) >> _WIRE_FLAG_OUTCOME_SHIFT
                frame.outcome = _WIRE_CODE_TO_OUTCOME[outcome_code]

        entropy_header, clock_rng_entries = entropy_and_clocks
        return cls(
            sync_ring=sync_ring,
            entropy_header=entropy_header,
            clock_rng_entries=clock_rng_entries,
            wire_frames=wire_frames,
            env_file_table=env_file_table,
            failure_anchor=failure_anchor,
            site_table=site_table if site_table is not None else {},
            wire_frames_truncated=wire_frames_truncated,
            wire_frames_dropped=wire_frames_dropped,
        )

    def _stage_binary_temp_file(self, dest: Path) -> Path:
        parent = dest.parent
        encoded = self.encode_binary()
        seq = next(_TMP_FILE_COUNTER)
        tmp = dest.with_name(
            f".{dest.name}.tmp.{os.getpid()}.{_orig.orig_get_ident()}.{seq}"
        )
        with _orig.suspend_blockbuster():
            if str(parent) not in ("", "."):
                _orig.orig_os_makedirs(str(parent), exist_ok=True)
            try:
                with _orig.orig_builtins_open(tmp, "wb") as fh:
                    fh.write(encoded)
                    fh.flush()
                    os.fsync(fh.fileno())
            except BaseException:
                try:
                    _orig.orig_os_unlink(str(tmp))
                except OSError:
                    pass
                raise
        return tmp

    def write_binary_file(self, path: str | Path) -> Path:
        dest = Path(path)
        tmp = self._stage_binary_temp_file(dest)
        with _orig.suspend_blockbuster():
            try:
                _orig.orig_os_replace(str(tmp), str(dest))
            except BaseException:
                try:
                    _orig.orig_os_unlink(str(tmp))
                except OSError:
                    pass
                raise
        return dest

    @classmethod
    def read_binary_file(cls, path: str | Path) -> CapsuleV2:
        src = Path(path)
        with _orig.orig_builtins_open(src, "rb") as fh:
            data = fh.read()
        return cls.decode_binary(data)

    def content_sha256(self) -> str:
        encoded = self.encode_binary()
        return encoded[-FOOTER_LEN:].hex()

    def failure_signature(self) -> str:
        top_frame = (
            self.failure_anchor.stack_frames[0]
            if self.failure_anchor.stack_frames
            else ""
        )
        return (
            f"{escape_surrogate_str(self.failure_anchor.exception_class.strip())}:"
            f"{escape_surrogate_str(self.failure_anchor.message.strip())}:"
            f"{escape_surrogate_str(top_frame.strip())}"
        )

    def to_dict(self) -> dict[str, Any]:
        """Convert to a UTF-8 JSON-safe camelCase dict with deterministic ordering and escaped surrogates."""
        eh = self.entropy_header
        ef = self.env_file_table
        fa = self.failure_anchor
        payload: dict[str, Any] = {
            "syncRing": [
                {
                    "threadId": int(e.thread_id) & _MASK64,
                    "lamportClock": int(e.lamport_clock) & _MASK64,
                    "opKind": SyncOpKind(e.op_kind).name.lower(),
                    "resourceId": int(e.resource_id) & _MASK64,
                    "siteId": _validate_site_id(e.site_id, field_name="SyncRingEntry.site_id"),
                }
                for e in self.sync_ring
            ],
            "entropyHeader": {
                "masterEntropySeed": int(eh.master_entropy_seed) & _MASK64,
                "salt32l": int(eh.salt32l) if eh.salt32l is not None else None,
                "pythonHashSeed": (
                    int(eh.python_hash_seed) & _MASK32
                    if eh.python_hash_seed is not None
                    else None
                ),
                "virtualClockEpochNs": int(eh.virtual_clock_epoch_ns),
                "timezone": escape_surrogate_str(eh.timezone),
                "locale": escape_surrogate_str(eh.locale),
            },
            "clockRngEntries": [
                {
                    "seq": int(c.seq) & _MASK64,
                    "threadId": int(c.thread_id) & _MASK64,
                    "kind": ClockRngKind(c.kind).name.lower(),
                    "siteId": _validate_site_id(c.site_id, field_name="ClockRngEntry.site_id"),
                    "valueU64": int(c.value_u64) & _MASK64,
                    "valueI64": int(c.value_i64),
                }
                for c in self.clock_rng_entries
            ],
            "wireFrames": [
                {
                    "connId": int(f.conn_id) & _MASK64,
                    "protocol": WireProtocol(f.protocol).name.lower(),
                    "direction": WireDirection(f.direction).name.lower(),
                    "seq": int(f.seq) & _MASK64,
                    "payloadBytes": list(bytes(f.payload_bytes)),
                    **({"peek": True} if f.peek else {}),
                    **(
                        {"outcome": normalize_wire_outcome(getattr(f, "outcome", "data"))}
                        if normalize_wire_outcome(getattr(f, "outcome", "data")) != "data"
                        else {}
                    ),
                }
                for f in self.wire_frames
            ],
            "envFileTable": {
                "envVars": {
                    ek: escape_surrogate_str(v)
                    for ek, v in sorted(
                        ((escape_surrogate_str(k), val) for k, val in ef.env_vars.items()),
                        key=lambda kv: kv[0],
                    )
                },
                "sysProps": {
                    ek: escape_surrogate_str(v)
                    for ek, v in sorted(
                        ((escape_surrogate_str(k), val) for k, val in ef.sys_props.items()),
                        key=lambda kv: kv[0],
                    )
                },
                "workspaceFilesRead": [
                    escape_surrogate_str(p) for p in ef.workspace_files_read
                ],
                "workerPrefixTests": [
                    escape_surrogate_str(t) for t in ef.worker_prefix_tests
                ],
            },
            "failureAnchor": {
                "targetId": escape_surrogate_str(fa.target_id),
                "exceptionClass": escape_surrogate_str(fa.exception_class),
                "message": escape_surrogate_str(fa.message),
                "stackFrames": [escape_surrogate_str(sf) for sf in fa.stack_frames],
                "frozenBeforeTeardown": bool(fa.frozen_before_teardown),
                "sampledThreads": [
                    {
                        "threadId": int(t.thread_id) & _MASK64,
                        "name": escape_surrogate_str(t.name),
                        "state": escape_surrogate_str(t.state),
                        "stackFrames": [
                            escape_surrogate_str(tf) for tf in t.stack_frames
                        ],
                    }
                    for t in fa.sampled_threads
                ],
            },
        }
        if self.site_table:
            validated_sites = _validate_site_table(self.site_table)
            payload["siteTable"] = {
                str(sid): escape_surrogate_str(sym)
                for sid, sym in sorted(validated_sites.items(), key=lambda kv: kv[0])
            }
        if self.wire_frames_truncated or self.wire_frames_dropped > 0:
            payload["wireFramesTruncated"] = True
            payload["wireFramesDropped"] = int(self.wire_frames_dropped)
        return payload

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> CapsuleV2:
        """Reconstruct CapsuleV2 from :meth:`to_dict`, restoring escaped surrogates."""
        sync_ring = [
            SyncRingEntry(
                thread_id=int(e["threadId"]),
                lamport_clock=int(e["lamportClock"]),
                op_kind=SyncOpKind[str(e["opKind"]).upper()],
                resource_id=int(e["resourceId"]),
                site_id=_validate_site_id(e["siteId"], field_name="syncRing.siteId"),
            )
            for e in data.get("syncRing", [])
        ]
        eh_raw = data.get("entropyHeader", {})
        entropy_header = EntropyHeader(
            master_entropy_seed=int(eh_raw.get("masterEntropySeed", 0)),
            salt32l=int(eh_raw["salt32l"]) if eh_raw.get("salt32l") is not None else None,
            python_hash_seed=(
                int(eh_raw["pythonHashSeed"])
                if eh_raw.get("pythonHashSeed") is not None
                else None
            ),
            virtual_clock_epoch_ns=int(eh_raw.get("virtualClockEpochNs", 0)),
            timezone=unescape_surrogate_str(str(eh_raw.get("timezone", "UTC"))),
            locale=unescape_surrogate_str(str(eh_raw.get("locale", "C"))),
        )
        clock_rng_entries = [
            ClockRngEntry(
                seq=int(c["seq"]),
                thread_id=int(c["threadId"]),
                kind=ClockRngKind[str(c["kind"]).upper()],
                site_id=_validate_site_id(c["siteId"], field_name="clockRngEntries.siteId"),
                value_u64=int(c["valueU64"]),
                value_i64=int(c["valueI64"]),
            )
            for c in data.get("clockRngEntries", [])
        ]
        wire_frames = [
            WireFrame(
                conn_id=int(f["connId"]),
                protocol=WireProtocol[str(f["protocol"]).upper()],
                direction=WireDirection[str(f["direction"]).upper()],
                seq=int(f["seq"]),
                payload_bytes=validate_wire_byte_list(
                    f["payloadBytes"] if "payloadBytes" in f else [],
                    field_name="payloadBytes",
                ),
                peek=bool(f.get("peek", False)),
                outcome=normalize_wire_outcome(f.get("outcome", "data")),
            )
            for f in data.get("wireFrames", [])
        ]
        eft_raw = data.get("envFileTable", {})
        env_file_table = EnvFileTable(
            env_vars={
                unescape_surrogate_str(str(k)): unescape_surrogate_str(str(v))
                for k, v in dict(eft_raw.get("envVars", {})).items()
            },
            sys_props={
                unescape_surrogate_str(str(k)): unescape_surrogate_str(str(v))
                for k, v in dict(eft_raw.get("sysProps", {})).items()
            },
            workspace_files_read=[
                unescape_surrogate_str(str(p))
                for p in eft_raw.get("workspaceFilesRead", [])
            ],
            worker_prefix_tests=[
                unescape_surrogate_str(str(t))
                for t in eft_raw.get("workerPrefixTests", [])
            ],
        )
        fa_raw = data.get("failureAnchor", {})
        sampled_threads = [
            SampledThread(
                thread_id=int(t["threadId"]),
                name=unescape_surrogate_str(str(t.get("name", ""))),
                state=unescape_surrogate_str(str(t.get("state", ""))),
                stack_frames=[
                    unescape_surrogate_str(str(sf)) for sf in t.get("stackFrames", [])
                ],
            )
            for t in fa_raw.get("sampledThreads", [])
        ]
        failure_anchor = FailureAnchor(
            target_id=unescape_surrogate_str(str(fa_raw.get("targetId", ""))),
            exception_class=unescape_surrogate_str(str(fa_raw.get("exceptionClass", ""))),
            message=unescape_surrogate_str(str(fa_raw.get("message", ""))),
            stack_frames=[
                unescape_surrogate_str(str(sf)) for sf in fa_raw.get("stackFrames", [])
            ],
            frozen_before_teardown=bool(fa_raw.get("frozenBeforeTeardown", False)),
            sampled_threads=sampled_threads,
        )
        raw_site_table = data.get("siteTable", {})
        if not isinstance(raw_site_table, dict):
            raise ValueError(f"siteTable must be a dict, got {type(raw_site_table).__name__}")
        site_table: dict[int, str] = {}
        for k, v in raw_site_table.items():
            if isinstance(k, bool):
                raise ValueError(f"siteTable key must be an unsigned 32-bit integer, got {k!r}")
            if isinstance(k, int):
                raw_sid = k
            elif isinstance(k, str):
                raw_sid = int(k, 10)
            else:
                raise ValueError(f"siteTable key must be an unsigned 32-bit integer, got {k!r}")
            sid = _validate_site_id(raw_sid, field_name="siteTable key")
            if sid in site_table:
                raise ValueError(f"duplicate site_id {sid} in siteTable")
            site_table[sid] = unescape_surrogate_str(str(v))
        raw_dropped = (
            data["wireFramesDropped"]
            if "wireFramesDropped" in data
            else data.get("wire_frames_dropped", 0)
        )
        if raw_dropped is None:
            raw_dropped = 0
        if isinstance(raw_dropped, bool) or not isinstance(raw_dropped, int) or raw_dropped < 0:
            raise ValueError(f"wireFramesDropped must be a non-negative integer, got {raw_dropped!r}")
        raw_truncated = (
            data["wireFramesTruncated"]
            if "wireFramesTruncated" in data
            else data.get("wire_frames_truncated", False)
        )
        return cls(
            sync_ring=sync_ring,
            entropy_header=entropy_header,
            clock_rng_entries=clock_rng_entries,
            wire_frames=wire_frames,
            env_file_table=env_file_table,
            failure_anchor=failure_anchor,
            site_table=site_table,
            wire_frames_truncated=bool(raw_truncated) or raw_dropped > 0,
            wire_frames_dropped=int(raw_dropped),
        )

    def encode_json(self, *, indent: int | None = None) -> bytes:
        """Encode this capsule deterministically to UTF-8 JSON with escaped surrogates."""
        text = json.dumps(
            self.to_dict(),
            indent=indent,
            separators=(",", ":") if indent is None else None,
            ensure_ascii=False,
        )
        if indent is not None:
            text += "\n"
        return text.encode("utf-8")

    @classmethod
    def decode_json(cls, data: bytes | str) -> CapsuleV2:
        """Decode a UTF-8 JSON capsule created by :meth:`encode_json`."""
        text = data.decode("utf-8") if isinstance(data, (bytes, bytearray, memoryview)) else data
        parsed = json.loads(text)
        if not isinstance(parsed, dict):
            raise ValueError("capsule-v2 JSON payload must be an object")
        return cls.from_dict(parsed)


def _capture_default_locale() -> str:
    try:
        loc = _locale.setlocale(_locale.LC_CTYPE)
        if loc:
            return str(loc)
    except Exception:
        pass
    try:
        lang, enc = _locale.getlocale()
        if lang and enc:
            return f"{lang}.{enc}"
        if lang:
            return str(lang)
    except Exception:
        pass
    return "C"


def _capture_python_hash_seed() -> int | None:
    raw = _orig.orig_os_getenv("PYTHONHASHSEED")
    if raw is None:
        return None
    stripped = raw.strip()
    if not stripped or stripped.lower() == "random":
        return None
    try:
        val = int(stripped, 10)
    except ValueError:
        return None
    if val < 0:
        return None
    return val & _MASK32


def _is_hex_sha1(value: str) -> bool:
    if len(value) != 40:
        return False
    return all(ch in "0123456789abcdefABCDEF" for ch in value)


def _read_git_head_sha(rootpath: str | Path | None) -> str | None:
    """Fast, zero-subprocess lookup of the current git HEAD 40-char hex SHA."""
    try:
        with _orig.suspend_blockbuster():
            start_raw = (
                _orig.safe_realpath(rootpath)
                if rootpath is not None
                else _orig.safe_realpath(_orig.orig_os_getcwd())
            )
            cur = Path(start_raw)
            if cur.is_file():
                cur = cur.parent
            git_dir: Path | None = None
            while True:
                candidate = cur / ".git"
                if candidate.is_dir():
                    git_dir = candidate
                    break
                if candidate.is_file():
                    with _orig.orig_builtins_open(candidate, "r", encoding="utf-8") as fh:
                        line = fh.readline().strip()
                    if line.startswith("gitdir:"):
                        raw_gd = line[7:].strip()
                        gd_path = Path(raw_gd)
                        if not gd_path.is_absolute():
                            gd_path = (cur / gd_path).resolve()
                        if gd_path.is_dir():
                            git_dir = gd_path
                            break
                parent = cur.parent
                if parent == cur:
                    break
                cur = parent
            if git_dir is None:
                return None
            head_path = git_dir / "HEAD"
            if not head_path.is_file():
                return None
            with _orig.orig_builtins_open(head_path, "r", encoding="utf-8") as fh:
                head_text = fh.read().strip()
            if head_text.startswith("ref:"):
                ref_name = head_text[4:].strip()
                if not ref_name:
                    return None
                ref_path = git_dir / ref_name
                if ref_path.is_file():
                    with _orig.orig_builtins_open(ref_path, "r", encoding="utf-8") as fh:
                        sha = fh.read().strip()
                    return sha.lower() if _is_hex_sha1(sha) else None
                packed_refs = git_dir / "packed-refs"
                if packed_refs.is_file():
                    with _orig.orig_builtins_open(packed_refs, "r", encoding="utf-8") as fh:
                        for raw_line in fh:
                            stripped = raw_line.strip()
                            if not stripped or stripped.startswith("#") or stripped.startswith("^"):
                                continue
                            parts = stripped.split(" ", 1)
                            if len(parts) == 2 and parts[1].strip() == ref_name:
                                sha = parts[0].strip()
                                return sha.lower() if _is_hex_sha1(sha) else None
                return None
            return head_text.lower() if _is_hex_sha1(head_text) else None
    except Exception:
        return None


def _relativize_frame(frame: str, rootpath: str | None) -> str:
    """Turn '/abs/root/tests/test_foo.py:12:fn' into 'tests/test_foo.py:12:fn' under rootpath."""
    if not rootpath or not frame:
        return frame
    parts = frame.rsplit(":", 2)
    if len(parts) != 3:
        return frame
    filepath, lineno, func = parts
    if not filepath or filepath.startswith("<"):
        return frame
    try:
        norm_root = _orig.safe_realpath(rootpath)
        norm_file = _orig.safe_realpath(filepath)
        rel = _orig.safe_relpath(norm_file, norm_root)
        if rel != "." and rel != ".." and not rel.startswith(".." + os.sep):
            return f"{rel.replace(os.sep, '/')}:{lineno}:{func}"
    except Exception:
        pass
    return frame


def _format_frame_stack(frame: object) -> list[str]:
    try:
        summary = traceback.extract_stack(frame)
    except Exception:
        return []
    return [f"{fs.filename}:{fs.lineno}:{fs.name}" for fs in summary]


def _sample_live_threads() -> list[SampledThread]:
    try:
        frames_by_tid = sys._current_frames()
    except Exception:
        frames_by_tid = {}

    threads = list(_orig.orig_enumerate())
    sampled: list[SampledThread] = []
    seen_tids: set[int] = set()

    for thread in threads:
        raw_tid = getattr(thread, "ident", None)
        tid = (int(raw_tid) & _MASK64) if raw_tid is not None else 0
        if raw_tid is not None:
            seen_tids.add(int(raw_tid))
        frame = frames_by_tid.get(raw_tid) if raw_tid is not None else None
        stack_frames = _format_frame_stack(frame) if frame is not None else []
        state = "RUNNABLE" if thread.is_alive() else "TERMINATED"
        sampled.append(
            SampledThread(
                thread_id=tid,
                name=str(getattr(thread, "name", "") or ""),
                state=state,
                stack_frames=stack_frames,
            )
        )

    for raw_tid, frame in sorted(frames_by_tid.items(), key=lambda kv: kv[0]):
        if raw_tid in seen_tids:
            continue
        sampled.append(
            SampledThread(
                thread_id=int(raw_tid) & _MASK64,
                name=f"Thread-{raw_tid}",
                state="RUNNABLE",
                stack_frames=_format_frame_stack(frame),
            )
        )

    return sampled


def _unlink_quietly(path: str | Path) -> None:
    with _orig.suspend_blockbuster():
        try:
            _orig.orig_os_unlink(str(path))
        except OSError:
            pass


def _resolve_active_scheduler_wall_epoch_ns() -> int | None:
    try:
        from .scheduler import get_active_scheduler
    except Exception:
        return None
    sched = get_active_scheduler()
    if sched is None or getattr(sched, "_finished", False):
        return None
    epoch_ns = getattr(sched, "base_wall_epoch_ns", None)
    return int(epoch_ns) if epoch_ns is not None else None


class CapsuleV2Recorder:
    """Bounded always-on in-memory recorder that freezes into CapsuleV2 on failure."""

    def __init__(
        self,
        *,
        output_path: str | Path | None = None,
        master_entropy_seed: int = 0,
        sync_ring_capacity: int = 8192,
        clock_rng_capacity: int = 4096,
        wire_frame_capacity: int = 2048,
    ) -> None:
        if sync_ring_capacity < 0 or clock_rng_capacity < 0 or wire_frame_capacity < 0:
            raise ValueError("ring capacities must be non-negative")
        self._lock = _orig.orig_Lock()
        self._freeze_cond = _orig.RawCondition(self._lock)
        self._publish_lock = (
            _orig.orig_raw_RLock()
            if _orig.orig_raw_RLock is not None
            else _orig.orig_RLock()
        )
        self._output_path: Path | None = Path(output_path) if output_path is not None else None
        self._master_entropy_seed: int = int(master_entropy_seed) & _MASK64
        self._sync_ring: collections.deque[SyncRingEntry] = collections.deque(
            maxlen=sync_ring_capacity
        )
        self._clock_rng_entries: collections.deque[ClockRngEntry] = collections.deque(
            maxlen=clock_rng_capacity
        )
        self._wire_frames: collections.deque[WireFrame] = collections.deque(
            maxlen=wire_frame_capacity
        )
        self._wire_frames_dropped: int = 0
        self._env_vars: dict[str, str] = {}
        self._sys_props: dict[str, str] = {}
        self._workspace_files_read: list[str] = []
        self._workspace_files_seen: set[str] = set()
        self._worker_prefix_tests: list[str] = []
        self._entropy_header = EntropyHeader(master_entropy_seed=self._master_entropy_seed)
        self._lamport_clock: int = 0
        self._clock_rng_seq: int = 0
        self._wire_seq: int = 0
        self._current_target_id: str = ""
        self._frozen: bool = False
        self._frozen_capsule: CapsuleV2 | None = None
        self._freezing_tid: int | None = None
        self._freeze_epoch: int = 0
        self._session_failed_paths: set[str] = set()
        self._publishing_active: bool = False
        self._pending_publications: list[tuple[int, Path, Path]] = []
        self._pending_failed_paths: set[str] = set()
        self._rootpath: str | None = None

    @property
    def wire_frames_dropped(self) -> int:
        with self._lock:
            return self._wire_frames_dropped

    @property
    def wire_frames_truncated(self) -> bool:
        with self._lock:
            return self._wire_frames_dropped > 0

    @property
    def is_frozen(self) -> bool:
        with self._lock:
            return self._frozen

    @property
    def frozen_capsule(self) -> CapsuleV2 | None:
        with self._lock:
            return self._frozen_capsule

    @property
    def output_path(self) -> Path | None:
        with self._lock:
            return self._output_path

    @property
    def worker_prefix_tests(self) -> list[str]:
        with self._lock:
            return list(self._worker_prefix_tests)

    def _clear_per_test_locked(self) -> None:
        self._sync_ring.clear()
        self._clock_rng_entries.clear()
        self._wire_frames.clear()
        self._wire_frames_dropped = 0
        self._env_vars.clear()
        self._sys_props.clear()
        self._workspace_files_read.clear()
        self._workspace_files_seen.clear()
        self._lamport_clock = 0
        self._clock_rng_seq = 0
        self._wire_seq = 0
        self._frozen = False
        self._frozen_capsule = None
        self._freezing_tid = None
        self._freeze_epoch += 1
        self._freeze_cond.notify_all()

    def begin_test(
        self,
        target_id: str,
        *,
        output_path: str | Path | None = None,
        rootpath: str | Path | None = None,
    ) -> None:
        sched_epoch_ns = _resolve_active_scheduler_wall_epoch_ns()
        epoch_ns = (
            sched_epoch_ns
            if sched_epoch_ns is not None
            else int(_orig.orig_time_ns())
        )
        parsed_output_path = Path(output_path) if output_path is not None else None
        resolved_rootpath = (
            _orig.safe_realpath(rootpath) if rootpath is not None else None
        )
        tz = _orig.orig_os_getenv("TZ") or "UTC"
        py_hash_seed = _capture_python_hash_seed()
        default_locale = _capture_default_locale()
        with _orig.suspend_blockbuster():
            try:
                cwd: str | None = _orig.orig_os_getcwd()
            except OSError:
                cwd = None
        git_sha = _read_git_head_sha(resolved_rootpath)
        xdist = _orig.orig_os_getenv("PYTEST_XDIST_WORKER")
        with self._publish_lock:
            with self._lock:
                if parsed_output_path is not None:
                    self._output_path = parsed_output_path
                self._clear_per_test_locked()
                self._current_target_id = str(target_id)
                self._rootpath = resolved_rootpath
                self._entropy_header = EntropyHeader(
                    master_entropy_seed=self._master_entropy_seed,
                    salt32l=None,
                    python_hash_seed=py_hash_seed,
                    virtual_clock_epoch_ns=epoch_ns,
                    timezone=tz,
                    locale=default_locale,
                )
                self._sys_props["python.version"] = (
                    f"{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro}"
                )
                self._sys_props["sys.platform"] = sys.platform
                self._sys_props["python.executable"] = sys.executable
                self._sys_props["python.prefix"] = sys.prefix
                if cwd is not None:
                    self._sys_props["cwd"] = cwd
                if self._rootpath:
                    self._sys_props["project.rootpath"] = self._rootpath
                if git_sha:
                    self._sys_props["git.sha"] = git_sha
                if xdist:
                    self._sys_props["pytest.xdist_worker"] = xdist

    def record_sync(
        self,
        op_kind: SyncOpKind,
        resource_id: int,
        site_id: int = 0,
        thread_id: int | None = None,
    ) -> None:
        valid_site_id = _validate_site_id(site_id, field_name="site_id")
        with self._lock:
            if self._frozen:
                return
            self._lamport_clock += 1
            tid = (
                _orig.orig_get_ident() if thread_id is None else int(thread_id)
            ) & _MASK64
            self._sync_ring.append(
                SyncRingEntry(
                    thread_id=tid,
                    lamport_clock=self._lamport_clock,
                    op_kind=SyncOpKind(op_kind),
                    resource_id=int(resource_id) & _MASK64,
                    site_id=valid_site_id,
                )
            )

    def record_clock_rng(
        self,
        kind: ClockRngKind,
        value_u64: int = 0,
        value_i64: int = 0,
        site_id: int = 0,
        thread_id: int | None = None,
    ) -> None:
        valid_site_id = _validate_site_id(site_id, field_name="site_id")
        with self._lock:
            if self._frozen:
                return
            self._clock_rng_seq += 1
            tid = (
                _orig.orig_get_ident() if thread_id is None else int(thread_id)
            ) & _MASK64
            self._clock_rng_entries.append(
                ClockRngEntry(
                    seq=self._clock_rng_seq,
                    thread_id=tid,
                    kind=ClockRngKind(kind),
                    site_id=valid_site_id,
                    value_u64=int(value_u64) & _MASK64,
                    value_i64=int(value_i64),
                )
            )

    def record_wire_frame(
        self,
        conn_id: int,
        protocol: WireProtocol,
        direction: WireDirection,
        payload_bytes: bytes,
        seq: int | None = None,
        peek: bool = False,
        outcome: str = "data",
    ) -> None:
        norm_outcome = normalize_wire_outcome(outcome)
        with self._lock:
            if self._frozen:
                return
            if seq is None:
                self._wire_seq += 1
                frame_seq = self._wire_seq
            else:
                frame_seq = int(seq) & _MASK64
            cap = self._wire_frames.maxlen
            if cap is not None and (cap == 0 or len(self._wire_frames) >= cap):
                self._wire_frames_dropped += 1
            self._wire_frames.append(
                WireFrame(
                    conn_id=int(conn_id) & _MASK64,
                    protocol=WireProtocol(protocol),
                    direction=WireDirection(direction),
                    seq=frame_seq,
                    payload_bytes=bytes(payload_bytes),
                    peek=bool(peek),
                    outcome=norm_outcome,
                )
            )

    def record_env_var(self, key: str, value: str) -> None:
        with self._lock:
            if self._frozen:
                return
            self._env_vars[str(key)] = str(value)

    def record_sys_prop(self, key: str, value: str) -> None:
        with self._lock:
            if self._frozen:
                return
            self._sys_props[str(key)] = str(value)

    def record_file_read(self, path: str) -> None:
        with self._lock:
            if self._frozen:
                return
            normalized = str(path)
            if normalized not in self._workspace_files_seen:
                self._workspace_files_seen.add(normalized)
                self._workspace_files_read.append(normalized)

    def _snapshot_entropy_header_locked(self) -> EntropyHeader:
        eh = self._entropy_header
        return EntropyHeader(
            master_entropy_seed=eh.master_entropy_seed,
            salt32l=eh.salt32l,
            python_hash_seed=eh.python_hash_seed,
            virtual_clock_epoch_ns=eh.virtual_clock_epoch_ns,
            timezone=eh.timezone,
            locale=eh.locale,
        )

    @staticmethod
    def _assemble_capsule_from_snapshot(
        *,
        sync_ring: list[SyncRingEntry],
        clock_rng_entries: list[ClockRngEntry],
        wire_frames: list[WireFrame],
        wire_frames_dropped: int = 0,
        env_vars: dict[str, str],
        sys_props: dict[str, str],
        workspace_files_read: list[str],
        worker_prefix_tests: list[str],
        entropy_snapshot: EntropyHeader,
        rootpath: str | None,
        target_id: str,
        exception_class: str,
        message: str,
        stack_frames: list[str] | None,
        frozen_before_teardown: bool,
        sampled_threads: list[SampledThread],
    ) -> CapsuleV2:
        env_file_table = EnvFileTable(
            env_vars=env_vars,
            sys_props=sys_props,
            workspace_files_read=workspace_files_read,
            worker_prefix_tests=worker_prefix_tests,
        )
        env_file_table.deduplicate_files()

        raw_frames = [str(frame) for frame in (stack_frames or [])]
        norm_frames = (
            [_relativize_frame(frame, rootpath) for frame in raw_frames]
            if rootpath
            else raw_frames
        )
        failure_anchor = FailureAnchor(
            target_id=str(target_id),
            exception_class=str(exception_class),
            message=str(message),
            stack_frames=norm_frames,
            frozen_before_teardown=bool(frozen_before_teardown),
            sampled_threads=sampled_threads,
        )
        return CapsuleV2(
            sync_ring=sync_ring,
            entropy_header=entropy_snapshot,
            clock_rng_entries=clock_rng_entries,
            wire_frames=wire_frames,
            env_file_table=env_file_table,
            failure_anchor=failure_anchor,
            wire_frames_truncated=(wire_frames_dropped > 0),
            wire_frames_dropped=wire_frames_dropped,
        )

    def freeze_on_failure(
        self,
        *,
        target_id: str,
        exception_class: str,
        message: str,
        stack_frames: list[str] | None = None,
        frozen_before_teardown: bool = True,
        sample_threads: bool = True,
    ) -> CapsuleV2:
        cur_tid = _orig.orig_get_ident()
        with self._lock:
            entry_epoch = self._freeze_epoch
            pre_wait_snapshot: dict[str, Any] | None = None
            while self._frozen and self._frozen_capsule is None:
                if self._freezing_tid == cur_tid:
                    # Re-entrant freeze from inside _sample_live_threads() (e.g. Thread.is_alive hook).
                    return self._assemble_capsule_from_snapshot(
                        sync_ring=list(self._sync_ring),
                        clock_rng_entries=list(self._clock_rng_entries),
                        wire_frames=list(self._wire_frames),
                        wire_frames_dropped=self._wire_frames_dropped,
                        env_vars=dict(self._env_vars),
                        sys_props=dict(self._sys_props),
                        workspace_files_read=list(self._workspace_files_read),
                        worker_prefix_tests=list(self._worker_prefix_tests),
                        entropy_snapshot=self._snapshot_entropy_header_locked(),
                        rootpath=self._rootpath,
                        target_id=target_id,
                        exception_class=exception_class,
                        message=message,
                        stack_frames=stack_frames,
                        frozen_before_teardown=frozen_before_teardown,
                        sampled_threads=[],
                    )
                if self._freeze_epoch != entry_epoch:
                    break
                if pre_wait_snapshot is None:
                    pre_wait_snapshot = {
                        "sync_ring": list(self._sync_ring),
                        "clock_rng_entries": list(self._clock_rng_entries),
                        "wire_frames": list(self._wire_frames),
                        "wire_frames_dropped": self._wire_frames_dropped,
                        "env_vars": dict(self._env_vars),
                        "sys_props": dict(self._sys_props),
                        "workspace_files_read": list(self._workspace_files_read),
                        "worker_prefix_tests": list(self._worker_prefix_tests),
                        "entropy_snapshot": self._snapshot_entropy_header_locked(),
                        "rootpath": self._rootpath,
                    }
                self._freeze_cond.wait()

            if self._freeze_epoch != entry_epoch:
                assert pre_wait_snapshot is not None
                return self._assemble_capsule_from_snapshot(
                    **pre_wait_snapshot,
                    target_id=target_id,
                    exception_class=exception_class,
                    message=message,
                    stack_frames=stack_frames,
                    frozen_before_teardown=frozen_before_teardown,
                    sampled_threads=[],
                )

            if self._frozen and self._frozen_capsule is not None:
                return self._frozen_capsule

            # Freeze and copy recorder-owned state under lock before sampling live threads.
            self._frozen = True
            self._freezing_tid = cur_tid
            freeze_epoch = entry_epoch
            sync_ring = list(self._sync_ring)
            clock_rng_entries = list(self._clock_rng_entries)
            wire_frames = list(self._wire_frames)
            wire_frames_dropped = self._wire_frames_dropped
            env_vars = dict(self._env_vars)
            sys_props = dict(self._sys_props)
            workspace_files_read = list(self._workspace_files_read)
            worker_prefix_tests = list(self._worker_prefix_tests)
            entropy_snapshot = self._snapshot_entropy_header_locked()
            rootpath = self._rootpath

        capsule: CapsuleV2 | None = None
        result_capsule: CapsuleV2 | None = None
        try:
            sampled_threads = _sample_live_threads() if sample_threads else []
            capsule = self._assemble_capsule_from_snapshot(
                sync_ring=sync_ring,
                clock_rng_entries=clock_rng_entries,
                wire_frames=wire_frames,
                wire_frames_dropped=wire_frames_dropped,
                env_vars=env_vars,
                sys_props=sys_props,
                workspace_files_read=workspace_files_read,
                worker_prefix_tests=worker_prefix_tests,
                entropy_snapshot=entropy_snapshot,
                rootpath=rootpath,
                target_id=target_id,
                exception_class=exception_class,
                message=message,
                stack_frames=stack_frames,
                frozen_before_teardown=frozen_before_teardown,
                sampled_threads=sampled_threads,
            )
        finally:
            with self._lock:
                if capsule is not None:
                    if self._frozen and self._freeze_epoch == freeze_epoch:
                        if self._frozen_capsule is None:
                            self._frozen_capsule = capsule
                        result_capsule = self._frozen_capsule
                    else:
                        result_capsule = capsule
                elif self._freeze_epoch == freeze_epoch and self._frozen_capsule is None:
                    self._frozen = False
                if self._freezing_tid == cur_tid:
                    self._freezing_tid = None
                    self._freeze_cond.notify_all()
        assert result_capsule is not None
        return result_capsule

    def _enqueue_pending_publication_locked(
        self, freeze_epoch: int, dest: Path, tmp: Path
    ) -> None:
        dest_key = str(dest)
        kept: list[tuple[int, Path, Path]] = []
        superseded_tmps: list[Path] = []
        for entry_epoch, entry_dest, entry_tmp in self._pending_publications:
            if str(entry_dest) == dest_key:
                superseded_tmps.append(entry_tmp)
            else:
                kept.append((entry_epoch, entry_dest, entry_tmp))
        kept.append((freeze_epoch, dest, tmp))
        self._pending_publications = kept
        self._pending_failed_paths.add(dest_key)
        for old_tmp in superseded_tmps:
            _unlink_quietly(old_tmp)

    def _drain_pending_publications_locked(self) -> set[str]:
        published_dests: set[str] = set()
        while self._pending_publications:
            _pending_epoch, pending_dest, pending_tmp = self._pending_publications.pop(0)
            dest_key = str(pending_dest)
            with _orig.suspend_blockbuster():
                try:
                    _orig.orig_os_replace(str(pending_tmp), dest_key)
                except BaseException:
                    _unlink_quietly(pending_tmp)
                    raise
            published_dests.add(dest_key)
            with self._lock:
                self._session_failed_paths.add(dest_key)
            if not any(str(d) == dest_key for _, d, _ in self._pending_publications):
                self._pending_failed_paths.discard(dest_key)
        self._pending_failed_paths.clear()
        return published_dests

    def _cleanup_pending_on_error_locked(self) -> None:
        remaining = [ptmp for _, _, ptmp in self._pending_publications]
        self._pending_publications.clear()
        self._pending_failed_paths.clear()
        self._publishing_active = False
        for ptmp in remaining:
            _unlink_quietly(ptmp)

    def flush_frozen(self, output_path: str | Path | None = None) -> Path | None:
        cur_tid = _orig.orig_get_ident()
        with self._lock:
            entry_epoch = self._freeze_epoch
            while (
                self._frozen
                and self._frozen_capsule is None
                and self._freezing_tid is not None
                and self._freezing_tid != cur_tid
            ):
                if self._freeze_epoch != entry_epoch:
                    return None
                self._freeze_cond.wait()
            if self._freeze_epoch != entry_epoch or not self._frozen or self._frozen_capsule is None:
                return None
            dest = Path(output_path) if output_path is not None else self._output_path
            if dest is None:
                return None
            capsule = self._frozen_capsule
            freeze_epoch = self._freeze_epoch

        # Stage serialization and temp-file write outside both locks so audit/file/time
        # hooks triggered during open() cannot deadlock or race with newer publications.
        tmp = capsule._stage_binary_temp_file(dest)

        with self._publish_lock:
            with self._lock:
                still_valid = self._freeze_epoch == freeze_epoch and self._frozen
            if not still_valid:
                _unlink_quietly(tmp)
                return None
            if self._publishing_active:
                self._enqueue_pending_publication_locked(freeze_epoch, dest, tmp)
                return dest
            self._publishing_active = True
            published_dests: set[str] = set()
            try:
                with _orig.suspend_blockbuster():
                    try:
                        _orig.orig_os_replace(str(tmp), str(dest))
                    except BaseException:
                        _unlink_quietly(tmp)
                        raise
                published_dests = self._drain_pending_publications_locked()
            except BaseException:
                self._cleanup_pending_on_error_locked()
                raise
            finally:
                self._publishing_active = False

            should_cleanup_dest = False
            with self._lock:
                if self._freeze_epoch == freeze_epoch and self._frozen:
                    self._session_failed_paths.add(str(dest))
                    return dest
                should_cleanup_dest = (
                    str(dest) not in self._session_failed_paths
                    and str(dest) not in published_dests
                    and (not self._frozen or self._freeze_epoch != freeze_epoch)
                )
            if should_cleanup_dest:
                _unlink_quietly(dest)
            return None

    def reset_on_pass(
        self,
        *,
        target_id: str | None = None,
        stale_capsule_path: str | Path | None = None,
    ) -> bool:
        explicit_stale = (
            Path(stale_capsule_path) if stale_capsule_path is not None else None
        )
        with self._publish_lock:
            with self._lock:
                self._clear_per_test_locked()
                self._current_target_id = ""
                if target_id is not None:
                    self._worker_prefix_tests.append(str(target_id))

                stale_path = (
                    explicit_stale if explicit_stale is not None else self._output_path
                )
                if stale_path is None:
                    return False
                stale_str = str(stale_path)
                if (
                    stale_str in self._session_failed_paths
                    or stale_str in self._pending_failed_paths
                ):
                    return False
                reset_epoch = self._freeze_epoch
            with self._lock:
                if (
                    self._freeze_epoch != reset_epoch
                    or self._frozen
                    or stale_str in self._session_failed_paths
                    or stale_str in self._pending_failed_paths
                ):
                    return False
            if self._publishing_active:
                with _orig.suspend_blockbuster():
                    try:
                        _orig.orig_os_unlink(stale_str)
                        return True
                    except FileNotFoundError:
                        return False
            self._publishing_active = True
            deleted = False
            try:
                with _orig.suspend_blockbuster():
                    try:
                        _orig.orig_os_unlink(stale_str)
                        deleted = True
                    except FileNotFoundError:
                        deleted = False
                self._drain_pending_publications_locked()
            except BaseException:
                self._cleanup_pending_on_error_locked()
                raise
            finally:
                self._publishing_active = False
            return deleted


_ACTIVE_RECORDER_LOCK = _orig.orig_Lock()
_ACTIVE_RECORDER: CapsuleV2Recorder | None = None


def get_active_capsule_recorder() -> CapsuleV2Recorder | None:
    """Return the process-wide active CapsuleV2Recorder, if any."""
    with _ACTIVE_RECORDER_LOCK:
        return _ACTIVE_RECORDER


def set_active_capsule_recorder(
    recorder: CapsuleV2Recorder | None,
) -> CapsuleV2Recorder | None:
    """Set the process-wide active CapsuleV2Recorder and return the previous one."""
    with _ACTIVE_RECORDER_LOCK:
        global _ACTIVE_RECORDER
        previous = _ACTIVE_RECORDER
        _ACTIVE_RECORDER = recorder
        return previous


__all__ = [
    "CAPSULE_V2_MAGIC",
    "CAPSULE_V2_SCHEMA_VERSION",
    "CAPSULE_V2_VERSION",
    "CapsuleV2",
    "CapsuleV2Recorder",
    "ClockRngEntry",
    "ClockRngKind",
    "EnvFileTable",
    "EntropyHeader",
    "FailureAnchor",
    "FOOTER_LEN",
    "HEADER_LEN",
    "MAX_SLAB_COUNT",
    "SLAB_COUNT",
    "SLAB_TAG_SITE_TABLE",
    "SLAB_TAG_WIRE_FLAGS",
    "SLAB_TAG_WIRE_META",
    "SampledThread",
    "SyncOpKind",
    "SyncRingEntry",
    "WireDirection",
    "WireFrame",
    "WireProtocol",
    "escape_surrogate_str",
    "get_active_capsule_recorder",
    "set_active_capsule_recorder",
    "unescape_surrogate_str",
    "validate_wire_byte_list",
]
