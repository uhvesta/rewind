"""Bridge to ``rewindpy._native`` with API-identical pure-Python fallback."""

from __future__ import annotations

import math
import struct
import types
import weakref
from dataclasses import dataclass
from typing import Any, Generic, Iterator, TypeVar

from . import _orig
from .bytecode_engine import (
    ACTION_DISABLE,
    ACTION_MEM_TRACE,
    ACTION_RMW_COMMIT,
    ACTION_SHARED_PREEMPT,
    CodeActionBitmap,
)

try:
    from . import _native as _native_mod  # type: ignore[attr-defined]
except ImportError:
    try:
        import rewindpy_native as _native_mod  # type: ignore[import-not-found]
    except ImportError:
        _native_mod = None

HAS_NATIVE: bool = bool(
    _native_mod is not None and getattr(_native_mod, "is_native", lambda: False)()
)

RING_CAPACITY = 65536
EVENT_SIZE = 32

KIND_READ = 0
KIND_WRITE = 1
KIND_ATTR_READ = 2
KIND_ATTR_WRITE = 3
KIND_SUBSCR_READ = 4
KIND_SUBSCR_WRITE = 5
KIND_GLOBAL_READ = 6
KIND_GLOBAL_WRITE = 7
KIND_DEREF_READ = 8
KIND_DEREF_WRITE = 9

FLAG_WRITE = 1
FLAG_RMW = 2

_WRITE_KINDS = frozenset(
    {
        KIND_WRITE,
        KIND_ATTR_WRITE,
        KIND_SUBSCR_WRITE,
        KIND_GLOBAL_WRITE,
        KIND_DEREF_WRITE,
    }
)

_FNV_OFFSET_BASIS = 0xCBF29CE484222325
_FNV_PRIME = 0x100000001B3
_MASK64 = 0xFFFFFFFFFFFFFFFF
_CACHE_MISSING = object()
_KT = TypeVar("_KT")
_VT = TypeVar("_VT")


class _IdentityWeakCache(Generic[_KT, _VT]):
    """Identity-keyed weak cache avoiding structural CodeType.__eq__/__hash__ collisions."""

    __slots__ = ("_entries", "__weakref__")

    def __init__(self) -> None:
        self._entries: dict[int, tuple[weakref.ref[_KT], _VT]] = {}

    def get(self, key: _KT, default: Any = None) -> Any:
        entry = self._entries.get(id(key))
        if entry is None:
            return default
        ref, val = entry
        if ref() is key:
            return val
        return default

    def __getitem__(self, key: _KT) -> _VT:
        val = self.get(key, _CACHE_MISSING)
        if val is _CACHE_MISSING:
            raise KeyError(key)
        return val  # type: ignore[return-value]

    def __setitem__(self, key: _KT, value: _VT) -> None:
        obj_id = id(key)
        entries = self._entries
        existing = entries.get(obj_id)
        if existing is not None and existing[0]() is key:
            entries[obj_id] = (existing[0], value)
            return

        cache_ref = weakref.ref(self)

        def _evict(
            dead_ref: weakref.ref[_KT],
            _oid: int = obj_id,
            _cref: weakref.ref[_IdentityWeakCache[_KT, _VT]] = cache_ref,
        ) -> None:
            cache = _cref()
            if cache is not None:
                cur = cache._entries.get(_oid)
                if cur is not None and cur[0] is dead_ref:
                    cache._entries.pop(_oid, None)

        entries[obj_id] = (weakref.ref(key, _evict), value)

    def __contains__(self, key: object) -> bool:
        entry = self._entries.get(id(key))
        return entry is not None and entry[0]() is key

    def pop(self, key: _KT, *args: Any) -> Any:
        if len(args) > 1:
            raise TypeError(f"pop expected at most 2 arguments, got {1 + len(args)}")
        obj_id = id(key)
        entry = self._entries.get(obj_id)
        if entry is not None and entry[0]() is key:
            removed = self._entries.pop(obj_id, None)
            if removed is not None and removed[0] is entry[0]:
                return removed[1]
        if args:
            return args[0]
        raise KeyError(key)

    def clear(self) -> None:
        self._entries.clear()

    def __len__(self) -> int:
        return sum(1 for ref, _ in list(self._entries.values()) if ref() is not None)


class _IdentityWeakSet(Generic[_KT]):
    """Identity-keyed weak set avoiding structural CodeType.__eq__/__hash__ collisions."""

    __slots__ = ("_entries", "__weakref__")

    def __init__(self) -> None:
        self._entries: dict[int, weakref.ref[_KT]] = {}

    def add(self, item: _KT) -> None:
        obj_id = id(item)
        entries = self._entries
        existing = entries.get(obj_id)
        if existing is not None and existing() is item:
            return

        set_ref = weakref.ref(self)

        def _evict(
            dead_ref: weakref.ref[_KT],
            _oid: int = obj_id,
            _sref: weakref.ref[_IdentityWeakSet[_KT]] = set_ref,
        ) -> None:
            wset = _sref()
            if wset is not None and wset._entries.get(_oid) is dead_ref:
                wset._entries.pop(_oid, None)

        entries[obj_id] = weakref.ref(item, _evict)

    def discard(self, item: _KT) -> None:
        obj_id = id(item)
        existing = self._entries.get(obj_id)
        if existing is not None and existing() is item:
            self._entries.pop(obj_id, None)

    def __contains__(self, item: object) -> bool:
        existing = self._entries.get(id(item))
        return existing is not None and existing() is item

    def clear(self) -> None:
        self._entries.clear()

    def __iter__(self) -> Iterator[_KT]:
        live: list[_KT] = []
        for ref in list(self._entries.values()):
            obj = ref()
            if obj is not None:
                live.append(obj)
        return iter(live)

    def __len__(self) -> int:
        return sum(1 for ref in list(self._entries.values()) if ref() is not None)

__all__ = [
    "ACTION_DISABLE",
    "ACTION_MEM_TRACE",
    "ACTION_RMW_COMMIT",
    "ACTION_SHARED_PREEMPT",
    "CodeActionTable",
    "EVENT_SIZE",
    "FLAG_RMW",
    "FLAG_WRITE",
    "HAS_NATIVE",
    "KIND_ATTR_READ",
    "KIND_ATTR_WRITE",
    "KIND_DEREF_READ",
    "KIND_DEREF_WRITE",
    "KIND_GLOBAL_READ",
    "KIND_GLOBAL_WRITE",
    "KIND_READ",
    "KIND_SUBSCR_READ",
    "KIND_SUBSCR_WRITE",
    "KIND_WRITE",
    "MemEvent",
    "NativeRingBuffer",
    "RING_CAPACITY",
    "get_default_action_table",
    "get_default_ring",
    "get_tls_state",
    "is_native_available",
    "set_tls_state",
    "stable_key_hash",
]


def _fnv1a_update(h: int, data: bytes) -> int:
    for byte in data:
        h ^= byte
        h = (h * _FNV_PRIME) & _MASK64
    return h


def _hash_canonical(h: int, key: Any) -> int:
    if key is None:
        return _fnv1a_update(h, b"N")
    if isinstance(key, bool):
        return _fnv1a_update(h, b"B\x01" if key else b"B\x00")
    if isinstance(key, int):
        nbytes = max(1, (key.bit_length() + 8) // 8)
        raw = key.to_bytes(nbytes, "little", signed=True)
        h = _fnv1a_update(h, b"I" + len(raw).to_bytes(4, "little"))
        return _fnv1a_update(h, raw)
    if isinstance(key, float):
        if math.isnan(key):
            return _fnv1a_update(h, b"Fnan")
        normalized = 0.0 if key == 0.0 else key
        return _fnv1a_update(h, b"F" + struct.pack("<d", normalized))
    if isinstance(key, str):
        raw = key.encode("utf-8", "surrogatepass")
        h = _fnv1a_update(h, b"S" + len(raw).to_bytes(4, "little"))
        return _fnv1a_update(h, raw)
    if isinstance(key, bytes):
        h = _fnv1a_update(h, b"Y" + len(key).to_bytes(4, "little"))
        return _fnv1a_update(h, key)
    if isinstance(key, bytearray):
        raw = bytes(key)
        h = _fnv1a_update(h, b"A" + len(raw).to_bytes(4, "little"))
        return _fnv1a_update(h, raw)
    if isinstance(key, memoryview):
        raw = key.tobytes()
        h = _fnv1a_update(h, b"M" + len(raw).to_bytes(4, "little"))
        return _fnv1a_update(h, raw)
    if isinstance(key, tuple):
        h = _fnv1a_update(h, b"T" + len(key).to_bytes(4, "little"))
        for item in key:
            h = _hash_canonical(h, item)
        return h
    if isinstance(key, list):
        h = _fnv1a_update(h, b"L" + len(key).to_bytes(4, "little"))
        for item in key:
            h = _hash_canonical(h, item)
        return h
    if isinstance(key, slice):
        h = _fnv1a_update(h, b"Z")
        h = _hash_canonical(h, key.start)
        h = _hash_canonical(h, key.stop)
        return _hash_canonical(h, key.step)
    if isinstance(key, (set, frozenset)):
        tag = b"E" if isinstance(key, frozenset) else b"e"
        h = _fnv1a_update(h, tag + len(key).to_bytes(4, "little"))
        for elem_h in sorted(stable_key_hash(item) for item in key):
            h = _fnv1a_update(h, elem_h.to_bytes(8, "little"))
        return h
    if isinstance(key, dict):
        h = _fnv1a_update(h, b"D" + len(key).to_bytes(4, "little"))
        pairs = sorted(
            (stable_key_hash(k), stable_key_hash(v)) for k, v in key.items()
        )
        for kh, vh in pairs:
            h = _fnv1a_update(h, kh.to_bytes(8, "little") + vh.to_bytes(8, "little"))
        return h

    type_name = type(key).__qualname__.encode("utf-8", "replace")
    rep = repr(key).encode("utf-8", "replace")
    h = _fnv1a_update(
        h,
        b"O" + len(type_name).to_bytes(4, "little") + type_name + len(rep).to_bytes(4, "little"),
    )
    return _fnv1a_update(h, rep)


def stable_key_hash(key: Any) -> int:
    """Compute a deterministic 64-bit FNV-1a hash over canonical type and value bytes."""
    return _hash_canonical(_FNV_OFFSET_BASIS, key)


@dataclass(slots=True)
class MemEvent:
    """Structured representation of a 32-byte memory access trace event."""

    obj_id: int
    key_hash: int
    tid: int
    step: int
    code_id_low: int
    offset: int
    kind: int
    flags: int
    label: str = ""
    loc: str = ""

    @property
    def is_write(self) -> bool:
        """Return ``True`` if this event represents a write or RMW mutation."""
        return bool(self.flags & FLAG_WRITE) or self.kind in _WRITE_KINDS

    def to_tuple(self) -> tuple[int, int, int, int, int, int, int, int]:
        """Return the compact 8-integer ring-buffer tuple."""
        return (
            self.obj_id,
            self.key_hash,
            self.tid,
            self.step,
            self.code_id_low,
            self.offset,
            self.kind,
            self.flags,
        )

    def to_dict(self) -> dict[str, Any]:
        """Return a JSON-friendly dictionary representation."""
        return {
            "obj_id": self.obj_id,
            "key_hash": self.key_hash,
            "tid": self.tid,
            "step": self.step,
            "code_id_low": self.code_id_low,
            "offset": self.offset,
            "kind": self.kind,
            "flags": self.flags,
            "label": self.label,
            "loc": self.loc,
            "is_write": self.is_write,
        }


_GLOBAL_BITMAP_OWNER_LOCK = _orig.orig_Lock()
_GLOBAL_BITMAP_OWNER_REF: weakref.ref[CodeActionTable] | None = None


def _claim_global_bitmap_table(owner: CodeActionTable) -> bool:
    """Reserve the legacy global native bitmap table for a single active owner."""
    global _GLOBAL_BITMAP_OWNER_REF
    with _GLOBAL_BITMAP_OWNER_LOCK:
        cur = _GLOBAL_BITMAP_OWNER_REF() if _GLOBAL_BITMAP_OWNER_REF is not None else None
        if cur is not None and cur is not owner:
            return False

        def _release(dead_ref: weakref.ref[CodeActionTable]) -> None:
            global _GLOBAL_BITMAP_OWNER_REF
            with _GLOBAL_BITMAP_OWNER_LOCK:
                if _GLOBAL_BITMAP_OWNER_REF is dead_ref:
                    _GLOBAL_BITMAP_OWNER_REF = None
                    mod = _native_mod
                    if mod is not None and hasattr(mod, "clear_all_bitmaps"):
                        try:
                            mod.clear_all_bitmaps()
                        except Exception:
                            pass

        _GLOBAL_BITMAP_OWNER_REF = weakref.ref(owner, _release)
        return True


class CodeActionTable:
    """Per-code 2-bit action bitmap table backed by native C11 or identity weak cache."""

    def __init__(self, *, prefer_native: bool = True) -> None:
        self._bitmaps: _IdentityWeakCache[types.CodeType, bytes] = _IdentityWeakCache()
        self._lock = _orig.orig_Lock()
        self._native_table: Any = None
        self._owns_global_native = False
        self._use_native = False
        if prefer_native and HAS_NATIVE and _native_mod is not None:
            table_cls = getattr(_native_mod, "RewindBitmapTable", None)
            if table_cls is not None:
                self._native_table = table_cls()
                self._use_native = True
            elif _claim_global_bitmap_table(self):
                self._owns_global_native = True
                self._use_native = True

    @property
    def is_native(self) -> bool:
        """Return ``True`` when backed by the compiled C11 extension."""
        return self._use_native

    def set_code_bitmap(
        self,
        code: types.CodeType,
        bitmap: CodeActionBitmap | bytes | bytearray,
    ) -> None:
        """Store or replace the 2-bit action bitmap for ``code``."""
        if not isinstance(code, types.CodeType):
            raise TypeError(f"expected CodeType, got {type(code).__name__}")
        if isinstance(bitmap, CodeActionBitmap):
            raw = bitmap.to_bytes()
        elif isinstance(bitmap, (bytes, bytearray, memoryview)):
            raw = bytes(bitmap)
        else:
            raise TypeError(
                f"expected CodeActionBitmap, bytes, or bytearray, got {type(bitmap).__name__}"
            )

        if self._use_native:
            if self._native_table is not None:
                self._native_table.set_code_bitmap(code, raw)
                return
            if self._owns_global_native and _native_mod is not None:
                _native_mod.set_code_bitmap(code, raw)
                return
        with self._lock:
            self._bitmaps[code] = raw

    def lookup_action(self, code: types.CodeType, offset: int) -> int:
        """Return the 2-bit action (0..3) for ``(code, offset)``."""
        if offset < 0:
            return ACTION_DISABLE
        if self._use_native:
            if self._native_table is not None:
                return int(self._native_table.lookup_action(code, offset))
            if self._owns_global_native and _native_mod is not None:
                return int(_native_mod.lookup_action(code, offset))
        with self._lock:
            raw = self._bitmaps.get(code)
        if raw is None:
            return ACTION_DISABLE
        word_idx = offset >> 1
        if word_idx >= (len(code.co_code) >> 1):
            return ACTION_DISABLE
        byte_idx = word_idx >> 2
        if byte_idx >= len(raw):
            return ACTION_DISABLE
        return (raw[byte_idx] >> ((word_idx & 3) << 1)) & 0x3

    def clear_code_bitmap(self, code: types.CodeType) -> None:
        """Remove any registered bitmap for ``code``."""
        if self._use_native:
            if self._native_table is not None:
                self._native_table.clear_code_bitmap(code)
                return
            if self._owns_global_native and _native_mod is not None:
                _native_mod.clear_code_bitmap(code)
                return
        with self._lock:
            self._bitmaps.pop(code, None)

    def clear_all(self) -> None:
        """Clear all registered bitmaps in this table."""
        if self._use_native:
            if self._native_table is not None:
                self._native_table.clear_all_bitmaps()
                return
            if self._owns_global_native and _native_mod is not None:
                _native_mod.clear_all_bitmaps()
                return
        with self._lock:
            self._bitmaps.clear()


class NativeRingBuffer:
    """Memory event ring buffer backed by C11 2 MiB lock-free ring or pure Python."""

    def __init__(
        self,
        capacity: int = RING_CAPACITY,
        *,
        prefer_native: bool = True,
    ) -> None:
        if capacity <= 0:
            raise ValueError(f"capacity must be positive, got {capacity}")
        self._capacity = int(capacity)
        self._use_native = bool(
            prefer_native and HAS_NATIVE and self._capacity == RING_CAPACITY
        )
        self._ring: list[MemEvent | None] = (
            [] if self._use_native else [None] * self._capacity
        )
        self._write_seq = 0
        self._read_seq = 0
        self._lock = _orig.orig_Lock()
        self._native_session_id = 0
        if self._use_native and _native_mod is not None:
            self._reset_native_ring()

    def _reset_native_ring(self) -> None:
        assert _native_mod is not None
        reset_fn = getattr(_native_mod, "reset_ring", None)
        if reset_fn is not None:
            self._native_session_id = int(reset_fn())
        else:
            _native_mod.clear_ring()
            self._native_session_id = 1

    def _is_active_native_session(self) -> bool:
        if not (self._use_native and _native_mod is not None):
            return False
        sid_fn = getattr(_native_mod, "ring_session_id", None)
        if sid_fn is None:
            return True
        return int(sid_fn()) == self._native_session_id

    @property
    def is_native(self) -> bool:
        """Return ``True`` when backed by the compiled C11 lock-free ring."""
        return self._use_native

    def record_mem_event(
        self,
        obj_id: int,
        key_hash: int,
        tid: int,
        step: int,
        code_id: int,
        offset: int,
        kind: int,
        flags: int = 0,
        *,
        label: str = "",
        loc: str = "",
    ) -> int:
        """Record a memory event and return its assigned monotonic sequence number."""
        if self._use_native and _native_mod is not None:
            seq = _native_mod.record_mem_event(
                obj_id,
                key_hash,
                tid,
                step,
                code_id,
                offset,
                kind,
                flags,
                expected_session_id=self._native_session_id,
            )
            if seq is not None:
                return int(seq)
        with self._lock:
            if not self._ring:
                self._ring = [None] * self._capacity
            seq = self._write_seq
            self._write_seq = seq + 1
            idx = seq % self._capacity
            self._ring[idx] = MemEvent(
                obj_id=int(obj_id),
                key_hash=int(key_hash),
                tid=int(tid) & 0xFFFFFFFF,
                step=int(step) & 0xFFFFFFFF,
                code_id_low=int(code_id) & 0xFFFFFFFF,
                offset=int(offset) & 0xFFFF,
                kind=int(kind) & 0xFF,
                flags=int(flags) & 0xFF,
                label=label,
                loc=loc,
            )
            return seq

    def drain_events(self, max_events: int = 0) -> list[MemEvent]:
        """Drain up to ``max_events`` (0 = all) unread events, advancing read cursor."""
        if self._use_native and _native_mod is not None:
            raw = _native_mod.drain_events(
                max_events,
                expected_session_id=self._native_session_id,
            )
            if raw is not None:
                return [MemEvent(*t) for t in raw]
        with self._lock:
            if not self._ring:
                return []
            w = self._write_seq
            r = self._read_seq
            if w <= r:
                return []
            if w - r > self._capacity:
                r = w - self._capacity
            count = w - r
            if max_events > 0 and max_events < count:
                count = max_events
            out: list[MemEvent] = []
            for s in range(r, r + count):
                ev = self._ring[s % self._capacity]
                if ev is not None:
                    out.append(ev)
            self._read_seq = r + count
            return out

    def peek_events(self, limit: int = 256) -> list[MemEvent]:
        """Return up to ``limit`` most-recent unread events without advancing read cursor."""
        if limit <= 0:
            return []
        if self._use_native and _native_mod is not None:
            raw = _native_mod.peek_events(
                limit,
                expected_session_id=self._native_session_id,
            )
            if raw is not None:
                return [MemEvent(*t) for t in raw]
        with self._lock:
            if not self._ring:
                return []
            w = self._write_seq
            r = self._read_seq
            if w <= r:
                return []
            start = max(r, w - self._capacity)
            if w - start > limit:
                start = w - limit
            out: list[MemEvent] = []
            for s in range(start, w):
                ev = self._ring[s % self._capacity]
                if ev is not None:
                    out.append(ev)
            return out

    def recent_writers_for(
        self,
        obj_id: int,
        key_hash: int | None = None,
        *,
        limit: int = 32,
    ) -> list[MemEvent]:
        """Return up to ``limit`` most-recent unread write events matching ``obj_id``."""
        if limit <= 0:
            return []
        events = self.peek_events(limit=self._capacity)
        matched = [
            ev
            for ev in events
            if ev.is_write
            and ev.obj_id == obj_id
            and (key_hash is None or ev.key_hash == key_hash)
        ]
        if len(matched) > limit:
            return matched[-limit:]
        return matched

    def clear_ring(self) -> None:
        """Reset the ring buffer cursors and clear stored events."""
        with self._lock:
            if self._use_native and _native_mod is not None:
                cleared = _native_mod.clear_ring(
                    expected_session_id=self._native_session_id,
                )
                if cleared is False:
                    # Stale handle: reset only per-instance fallback storage without disturbing active native session.
                    self._ring = [None] * self._capacity
                    self._write_seq = 0
                    self._read_seq = 0
                    return
                self._ring = []
                self._write_seq = 0
                self._read_seq = 0
                return
            self._ring = [None] * self._capacity
            self._write_seq = 0
            self._read_seq = 0

    def ring_stats(self) -> tuple[int, int, int]:
        """Return ``(write_seq, read_seq, capacity)``."""
        if self._use_native and _native_mod is not None:
            stats = _native_mod.ring_stats(
                expected_session_id=self._native_session_id,
            )
            if stats is not None:
                w, r, cap = stats
                return (int(w), int(r), int(cap))
        with self._lock:
            return (self._write_seq, self._read_seq, self._capacity)


_DEFAULT_LOCK = _orig.orig_Lock()
_DEFAULT_ACTION_TABLE: CodeActionTable | None = None
_DEFAULT_RING: NativeRingBuffer | None = None
_TLS_FALLBACK = _orig.orig_local()


def get_default_action_table() -> CodeActionTable:
    """Return the process-wide default ``CodeActionTable`` singleton."""
    global _DEFAULT_ACTION_TABLE
    if _DEFAULT_ACTION_TABLE is None:
        with _DEFAULT_LOCK:
            if _DEFAULT_ACTION_TABLE is None:
                _DEFAULT_ACTION_TABLE = CodeActionTable()
    return _DEFAULT_ACTION_TABLE


def get_default_ring() -> NativeRingBuffer:
    """Return the process-wide default ``NativeRingBuffer`` singleton."""
    global _DEFAULT_RING
    if _DEFAULT_RING is None:
        with _DEFAULT_LOCK:
            if _DEFAULT_RING is None:
                _DEFAULT_RING = NativeRingBuffer()
    return _DEFAULT_RING


def set_tls_state(tid: int, step: int = 0, in_callback: int = 0) -> None:
    """Set the current thread's ``(tid, step, in_callback)`` TLS state."""
    if HAS_NATIVE and _native_mod is not None:
        _native_mod.set_tls_state(tid, step, in_callback)
    else:
        _TLS_FALLBACK.state = (int(tid), int(step), int(in_callback))


def get_tls_state() -> tuple[int, int, int]:
    """Return the current thread's ``(tid, step, in_callback)`` TLS state."""
    if HAS_NATIVE and _native_mod is not None:
        tid, step, in_cb = _native_mod.get_tls_state()
        return (int(tid), int(step), int(in_cb))
    return getattr(_TLS_FALLBACK, "state", (0, 0, 0))


def is_native_available() -> bool:
    """Return ``True`` if the compiled ``_native`` C11 extension is loaded."""
    return HAS_NATIVE
