"""SOTA flakiness detectors, async ecosystem guards, and opt-in boundary chaos controllers.

PYTEST_DONT_REWRITE
"""

from __future__ import annotations

import base64
import collections
import contextlib
import errno
import gc
import json
import locale as _locale
import operator
import os
import socket
import sys
import sysconfig
import time
import uuid
import warnings
import weakref
from dataclasses import dataclass, field
from enum import IntEnum
from pathlib import Path
from typing import TYPE_CHECKING, Any, Callable, Iterator
from urllib.parse import unquote, urlparse

from . import _orig
from .prng import SplitMix64

if TYPE_CHECKING:
    from .capsule_v2 import WireDirection, WireFrame, WireProtocol


# ---------------------------------------------------------------------------
# Fallback WireFrame types (used only if .capsule_v2 is not yet importable)
# ---------------------------------------------------------------------------


class _FallbackWireProtocol(IntEnum):
    TCP = 1
    HTTP = 2
    GRPC = 3
    JDBC = 4
    DB_API_2 = 5


class _FallbackWireDirection(IntEnum):
    INBOUND = 1
    OUTBOUND = 2


@dataclass
class _FallbackWireFrame:
    conn_id: int
    protocol: Any
    direction: Any
    seq: int
    payload_bytes: bytes
    peek: bool = False
    outcome: str = "data"


# ---------------------------------------------------------------------------
# 1. Runtime Config & Finding Model
# ---------------------------------------------------------------------------


@dataclass
class SotaFinding:
    """Structured finding produced by a SOTA flakiness or boundary detector."""

    detector: str
    message: str
    location: str = ""
    details: dict[str, Any] = field(default_factory=dict)


@dataclass
class SotaRuntimeConfig:
    """Runtime toggles for SOTA detectors and opt-in boundary chaos controllers."""

    seed: int = 0
    sql_row_shuffle: bool = False
    detect_wal_residue: bool = False
    detect_fs_case_mismatch: bool = False
    fail_on_fs_case_mismatch: bool = False
    detect_async_leaks: bool = False
    tz_chaos: bool = False
    locale_chaos: bool = False
    fs_chaos: bool = False
    dns_chaos: bool = False
    net_record: bool = False
    net_replay: bool = False
    net_replay_frames: list[Any] | None = None
    net_replay_path: str | Path | None = None
    net_replay_allow_unrecorded_outbound: bool = False
    free_threaded_delay: bool = False

    @property
    def any_enabled(self) -> bool:
        """Return True if any boolean detector or chaos flag is enabled."""
        return bool(
            self.sql_row_shuffle
            or self.detect_wal_residue
            or self.detect_fs_case_mismatch
            or self.fail_on_fs_case_mismatch
            or self.detect_async_leaks
            or self.tz_chaos
            or self.locale_chaos
            or self.fs_chaos
            or self.dns_chaos
            or self.net_record
            or self.net_replay
            or self.free_threaded_delay
        )


# ---------------------------------------------------------------------------
# 2. Free-Threaded Python (3.13t / 3.14t)
# ---------------------------------------------------------------------------


def is_free_threaded_python() -> bool:
    """Return True when running on a GIL-disabled / free-threaded Python build."""
    is_gil_enabled = getattr(sys, "_is_gil_enabled", None)
    if callable(is_gil_enabled):
        return not bool(is_gil_enabled())
    return sysconfig.get_config_var("Py_GIL_DISABLED") == 1


class FreeThreadedConflictAmplifier:
    """Deterministic micro-delay injector for exposing races on free-threaded Python."""

    def __init__(
        self,
        seed: int = 0,
        *,
        max_delay_us: int = 250,
        force_enable: bool = False,
        sleep_fn: Callable[[float], None] | None = None,
    ) -> None:
        self._seed = int(seed)
        self._max_delay_us = max(0, int(max_delay_us))
        self._force_enable = bool(force_enable)
        self._sleep_fn: Callable[[float], None] = (
            sleep_fn if sleep_fn is not None else _orig.orig_sleep
        )
        self._lock = _orig.orig_Lock()
        self._prng = SplitMix64(self._seed ^ 0x465447494C444C59)
        self.conflict_counts: dict[str, int] = {}
        self.total_conflicts: int = 0

    def on_conflict_site(self, site_id: str) -> float:
        """Record conflict and inject a deterministic micro-delay when enabled."""
        if not (self._force_enable or is_free_threaded_python()):
            return 0.0
        with self._lock:
            self.conflict_counts[site_id] = self.conflict_counts.get(site_id, 0) + 1
            self.total_conflicts += 1
            if self._max_delay_us <= 0:
                delay_s = 0.0
            else:
                delay_us = self._prng.next_bound(self._max_delay_us + 1)
                delay_s = delay_us * 1e-6
        self._sleep_fn(delay_s)
        return delay_s


# ---------------------------------------------------------------------------
# 3. SQL Row Shuffler & SQLite WAL Residue Detector
# ---------------------------------------------------------------------------

_IGNORED_SQL_LEADING_KEYWORDS = frozenset(
    {"PRAGMA", "INSERT", "UPDATE", "DELETE", "CREATE", "EXPLAIN", "ALTER", "DROP", "BEGIN", "COMMIT", "ROLLBACK", "VACUUM", "ATTACH", "DETACH"}
)
_DML_STOP_KEYWORDS = frozenset({"INSERT", "UPDATE", "DELETE"})


def _tokenize_sql_with_depth(sql: str) -> list[tuple[int, str, bool]]:
    """Lex SQL into (paren_depth, token_upper, is_word) stripping comments and literals."""
    tokens: list[tuple[int, str, bool]] = []
    n = len(sql)
    i = 0
    depth = 0

    while i < n:
        ch = sql[i]
        # Whitespace
        if ch.isspace():
            i += 1
            continue
        # Line comment -- ...
        if ch == "-" and i + 1 < n and sql[i + 1] == "-":
            nl = sql.find("\n", i + 2)
            i = n if nl == -1 else nl + 1
            continue
        # Block comment /* ... */
        if ch == "/" and i + 1 < n and sql[i + 1] == "*":
            end = sql.find("*/", i + 2)
            i = n if end == -1 else end + 2
            continue
        # Single-quoted or double-quoted literal
        if ch in ("'", '"'):
            quote = ch
            i += 1
            while i < n:
                if sql[i] == quote:
                    if i + 1 < n and sql[i + 1] == quote:
                        i += 2
                        continue
                    i += 1
                    break
                i += 1
            continue
        # Backtick-quoted identifier
        if ch == "`":
            i += 1
            while i < n:
                if sql[i] == "`":
                    if i + 1 < n and sql[i + 1] == "`":
                        i += 2
                        continue
                    i += 1
                    break
                i += 1
            continue
        # Parentheses
        if ch == "(":
            tokens.append((depth, "(", False))
            depth += 1
            i += 1
            continue
        if ch == ")":
            depth = max(0, depth - 1)
            tokens.append((depth, ")", False))
            i += 1
            continue
        # Word / keyword / identifier
        if ch.isalpha() or ch == "_":
            start = i
            i += 1
            while i < n and (sql[i].isalnum() or sql[i] in ("_", "$")):
                i += 1
            tokens.append((depth, sql[start:i].upper(), True))
            continue
        # Numeric or punctuation
        if ch.isdigit():
            start = i
            i += 1
            while i < n and (sql[i].isalnum() or sql[i] == "."):
                i += 1
            tokens.append((depth, sql[start:i], False))
            continue
        tokens.append((depth, ch, False))
        i += 1

    return tokens


def sql_select_lacks_top_level_order_by(sql: str) -> bool:
    """Return True iff SQL is a top-level SELECT (or WITH..SELECT) without top-level ORDER BY."""
    if not isinstance(sql, str) or not sql.strip():
        return False

    tokens = _tokenize_sql_with_depth(sql)
    top_tokens = [(idx, tok, is_word) for idx, (d, tok, is_word) in enumerate(tokens) if d == 0]
    if not top_tokens:
        return False

    first_idx, first_tok, first_is_word = top_tokens[0]
    if not first_is_word or first_tok in _IGNORED_SQL_LEADING_KEYWORDS:
        return False

    if first_tok == "SELECT":
        pass
    elif first_tok == "WITH":
        has_top_select = False
        for _, tok, is_word in top_tokens[1:]:
            if is_word and tok in _DML_STOP_KEYWORDS:
                return False
            if is_word and tok == "SELECT":
                has_top_select = True
        if not has_top_select:
            return False
    else:
        return False

    # Check for adjacent depth-0 keywords ORDER followed immediately by BY in token stream
    for pos in range(len(tokens) - 1):
        d1, tok1, w1 = tokens[pos]
        d2, tok2, w2 = tokens[pos + 1]
        if d1 == 0 and d2 == 0 and w1 and w2 and tok1 == "ORDER" and tok2 == "BY":
            return False

    return True


def _is_sqlite3_cursor(cursor: Any) -> bool:
    return any(
        getattr(cls, "__module__", "").split(".")[0] == "sqlite3"
        for cls in type(cursor).__mro__
    )


class _ShufflingCursorProxy:
    """Transparent DB-API cursor proxy that buffers and shuffles unordered SELECT rows."""

    def __init__(self, cursor: Any, shuffler: SqlRowShuffler, last_sql: str | None = None) -> None:
        self._cursor = cursor
        self._shuffler = shuffler
        self._last_sql: str | None = last_sql
        self._buffered_rows: list[Any] | None = None
        self._buf_idx: int = 0
        self._closed: bool = False

    def _reset_buffer(self, sql: str | None = None) -> None:
        self._last_sql = sql
        self._buffered_rows = None
        self._buf_idx = 0

    def _raise_closed_cursor_error(self) -> None:
        sqlite_mod = getattr(_orig, "_sqlite3", None)
        prog_err = getattr(sqlite_mod, "ProgrammingError", None) if sqlite_mod is not None else None
        if prog_err is not None:
            raise prog_err("Cannot operate on a closed cursor.")
        raise RuntimeError("Cannot operate on a closed cursor.")

    def _check_open(self) -> None:
        if self._closed:
            try:
                self._cursor.fetchone()
            except BaseException:
                raise
            self._raise_closed_cursor_error()
        if self._buffered_rows is not None:
            # Underlying cursor is already exhausted after fetchall(); calling fetchone()
            # lets sqlite3 verify both cursor and connection open state without consuming rows.
            self._cursor.fetchone()
        elif _is_sqlite3_cursor(self._cursor):
            # iter(cursor) verifies open cursor and open connection without consuming rows.
            iter(self._cursor)

    def _should_shuffle(self) -> bool:
        return self._last_sql is not None and sql_select_lacks_top_level_order_by(self._last_sql)

    def _ensure_buffered(self) -> list[Any]:
        self._check_open()
        if self._buffered_rows is None:
            raw_rows = list(self._cursor.fetchall())
            if self._last_sql is not None:
                self._buffered_rows = self._shuffler.shuffle_rows(self._last_sql, raw_rows)
            else:
                self._buffered_rows = raw_rows
            self._buf_idx = 0
        return self._buffered_rows

    def close(self) -> Any:
        self._closed = True
        self._reset_buffer(None)
        return self._cursor.close()

    def execute(self, sql: str, *args: Any, **kwargs: Any) -> Any:
        self._reset_buffer(sql if isinstance(sql, str) else None)
        res = self._cursor.execute(sql, *args, **kwargs)
        if res is self._cursor:
            return self
        return res

    def executemany(self, sql: str, *args: Any, **kwargs: Any) -> Any:
        self._reset_buffer(None)
        res = self._cursor.executemany(sql, *args, **kwargs)
        if res is self._cursor:
            return self
        return res

    def executescript(self, sql: str, *args: Any, **kwargs: Any) -> Any:
        self._reset_buffer(None)
        res = self._cursor.executescript(sql, *args, **kwargs)
        if res is self._cursor:
            return self
        return res

    @property
    def arraysize(self) -> Any:
        return self._cursor.arraysize

    @arraysize.setter
    def arraysize(self, value: Any) -> None:
        self._cursor.arraysize = value

    @property
    def row_factory(self) -> Any:
        return self._cursor.row_factory

    @row_factory.setter
    def row_factory(self, value: Any) -> None:
        self._cursor.row_factory = value

    def fetchone(self) -> Any:
        self._check_open()
        if not self._should_shuffle():
            return self._cursor.fetchone()
        rows = self._ensure_buffered()
        if self._buf_idx >= len(rows):
            return None
        row = rows[self._buf_idx]
        self._buf_idx += 1
        return row

    def fetchmany(self, size: int | None = None) -> list[Any]:
        self._check_open()
        if not self._should_shuffle():
            if size is None:
                return self._cursor.fetchmany()
            return self._cursor.fetchmany(size)
        raw_size = getattr(self._cursor, "arraysize", 1) if size is None else size
        effective_size = operator.index(raw_size)
        if effective_size <= 0:
            if self._buffered_rows is None:
                raw = self._cursor.fetchmany() if size is None else self._cursor.fetchmany(size)
                fetched = list(raw)
                if not fetched:
                    return []
                remaining = list(self._cursor.fetchall())
                combined = fetched + remaining
                if self._last_sql is not None:
                    combined = self._shuffler.shuffle_rows(self._last_sql, combined)
                self._buffered_rows = combined
                self._buf_idx = len(fetched)
                return list(combined[: len(fetched)])
            if _is_sqlite3_cursor(self._cursor) and sys.version_info < (3, 13):
                rows = self._buffered_rows
                rem = list(rows[self._buf_idx :])
                self._buf_idx = len(rows)
                return rem
            raw = self._cursor.fetchmany() if size is None else self._cursor.fetchmany(size)
            return list(raw) if raw else []
        rows = self._ensure_buffered()
        end = min(len(rows), self._buf_idx + effective_size)
        chunk = rows[self._buf_idx : end]
        self._buf_idx = end
        return chunk

    def fetchall(self) -> list[Any]:
        self._check_open()
        if not self._should_shuffle():
            return self._cursor.fetchall()
        rows = self._ensure_buffered()
        remaining = rows[self._buf_idx :]
        self._buf_idx = len(rows)
        return list(remaining)

    def __iter__(self) -> Iterator[Any]:
        self._check_open()
        if not self._should_shuffle():
            return iter(self._cursor)
        return self

    def __next__(self) -> Any:
        self._check_open()
        if not self._should_shuffle():
            return next(self._cursor)
        rows = self._ensure_buffered()
        if self._buf_idx >= len(rows):
            raise StopIteration
        row = rows[self._buf_idx]
        self._buf_idx += 1
        return row

    def __getattr__(self, name: str) -> Any:
        return getattr(self._cursor, name)


class _ShufflingConnectionProxy:
    """Transparent sqlite3.Connection proxy wrapping cursors with SqlRowShuffler."""

    def __init__(self, conn: Any, shuffler: SqlRowShuffler) -> None:
        object.__setattr__(self, "_conn", conn)
        object.__setattr__(self, "_shuffler", shuffler)

    def cursor(self, *args: Any, **kwargs: Any) -> Any:
        return self._shuffler.wrap_cursor(self._conn.cursor(*args, **kwargs))

    def execute(self, sql: str, *args: Any, **kwargs: Any) -> Any:
        cur = self._conn.execute(sql, *args, **kwargs)
        wrapped = self._shuffler.wrap_cursor(cur)
        if isinstance(wrapped, _ShufflingCursorProxy):
            wrapped._last_sql = sql if isinstance(sql, str) else None
        return wrapped

    def executemany(self, sql: str, *args: Any, **kwargs: Any) -> Any:
        cur = self._conn.executemany(sql, *args, **kwargs)
        return self._shuffler.wrap_cursor(cur)

    def commit(self) -> Any:
        return self._conn.commit()

    def rollback(self) -> Any:
        return self._conn.rollback()

    def close(self) -> Any:
        return self._conn.close()

    @property
    def row_factory(self) -> Any:
        return self._conn.row_factory

    @row_factory.setter
    def row_factory(self, value: Any) -> None:
        self._conn.row_factory = value

    @property
    def text_factory(self) -> Any:
        return self._conn.text_factory

    @text_factory.setter
    def text_factory(self, value: Any) -> None:
        self._conn.text_factory = value

    @property
    def isolation_level(self) -> Any:
        return self._conn.isolation_level

    @isolation_level.setter
    def isolation_level(self, value: Any) -> None:
        self._conn.isolation_level = value

    @property
    def autocommit(self) -> Any:
        return self._conn.autocommit

    @autocommit.setter
    def autocommit(self, value: Any) -> None:
        self._conn.autocommit = value

    def backup(self, target: Any, *args: Any, **kwargs: Any) -> Any:
        raw_target = target._conn if isinstance(target, _ShufflingConnectionProxy) else target
        return self._conn.backup(raw_target, *args, **kwargs)

    def __enter__(self) -> _ShufflingConnectionProxy:
        self._conn.__enter__()
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> Any:
        return self._conn.__exit__(exc_type, exc_val, exc_tb)

    def __getattr__(self, name: str) -> Any:
        return getattr(self._conn, name)

    def __setattr__(self, name: str, value: Any) -> None:
        if name in ("_conn", "_shuffler"):
            object.__setattr__(self, name, value)
            return
        setattr(self._conn, name, value)

    def __delattr__(self, name: str) -> None:
        if name in ("_conn", "_shuffler"):
            object.__delattr__(self, name)
            return
        delattr(self._conn, name)


class SqlRowShuffler:
    """Deterministic row shuffler for SQL SELECT queries lacking top-level ORDER BY."""

    def __init__(self, seed: int = 0) -> None:
        self._seed = int(seed)
        self._prng = SplitMix64(self._seed ^ 0x53514C5348554646)
        self._lock = _orig.orig_Lock()

    def shuffle_rows(self, sql: str, rows: list[Any]) -> list[Any]:
        """Deterministically Fisher-Yates shuffle rows when top-level ORDER BY is absent."""
        out = list(rows)
        if len(out) <= 1 or not sql_select_lacks_top_level_order_by(sql):
            return out
        with self._lock:
            for i in range(len(out) - 1, 0, -1):
                j = self._prng.next_bound(i + 1)
                out[i], out[j] = out[j], out[i]
        return out

    def wrap_cursor(self, cursor: Any) -> Any:
        """Return a transparent cursor proxy that shuffles unordered SELECT results."""
        if isinstance(cursor, _ShufflingCursorProxy):
            return cursor
        return _ShufflingCursorProxy(cursor, self)

    def wrap_connection(
        self,
        conn: Any,
        *,
        db_path: str | None = None,
        wal_detector: SqliteWalResidueDetector | None = None,
    ) -> Any:
        """Wrap a sqlite3 connection with row shuffling and optional WAL tracking."""
        if wal_detector is not None:
            wal_detector.track_connection(conn, db_path)
        if isinstance(conn, _ShufflingConnectionProxy):
            return conn
        return _ShufflingConnectionProxy(conn, self)


def _sqlite_db_path_to_fs_path(db_path: str | None) -> str | None:
    """Resolve a SQLite database identifier to a filesystem path, or None for in-memory DBs."""
    if not db_path:
        return None
    if db_path == ":memory:" or db_path.startswith("file::memory:"):
        return None
    if db_path.startswith("file:"):
        parsed = urlparse(db_path)
        if "mode=memory" in parsed.query:
            return None
        path_part = unquote(parsed.path)
        if parsed.netloc and parsed.netloc != "localhost":
            path_part = f"//{parsed.netloc}{path_part}"
        return path_part or None
    return db_path


class SqliteWalResidueDetector:
    """Detects uncommitted SQLite transactions and non-empty -wal files at test boundaries."""

    def __init__(self) -> None:
        self._lock = _orig.orig_Lock()
        self._tracked_conns: dict[int, tuple[weakref.ref[Any] | None, Any | None, str | None]] = {}
        self._tracked_paths: set[str] = set()
        self._findings: list[SotaFinding] = []

    def track_connection(self, conn: Any, db_path: str | None) -> None:
        """Register a connection and optional database file path for boundary checks."""
        with self._lock:
            if conn is not None:
                try:
                    ref: weakref.ref[Any] | None = weakref.ref(conn)
                    strong: Any | None = None
                except TypeError:
                    ref = None
                    strong = conn
                self._tracked_conns[id(conn)] = (ref, strong, db_path)
            fs_path = _sqlite_db_path_to_fs_path(db_path)
            if fs_path:
                self._tracked_paths.add(fs_path)

    def check_test_boundary(self, test_id: str = "") -> list[SotaFinding]:
        """Inspect tracked connections and DB paths for uncommitted transactions or WAL residue."""
        with self._lock:
            conn_entries = list(self._tracked_conns.values())
            paths = sorted(self._tracked_paths)

        new_findings: list[SotaFinding] = []

        for ref, strong, db_path in conn_entries:
            conn = ref() if ref is not None else strong
            if conn is None:
                continue
            try:
                in_tx = bool(getattr(conn, "in_transaction", False))
            except Exception:
                continue
            if in_tx:
                new_findings.append(
                    SotaFinding(
                        detector="sqlite_uncommitted_transaction",
                        message=f"SQLite connection left uncommitted transaction at test boundary ({db_path or '<unknown>'})",
                        location=test_id,
                        details={"db_path": db_path, "test_id": test_id},
                    )
                )

        for fs_path in paths:
            wal_path = f"{fs_path}-wal"
            try:
                if os.path.exists(wal_path):
                    wal_size = _orig.orig_os_stat(wal_path).st_size
                    if wal_size > 0:
                        new_findings.append(
                            SotaFinding(
                                detector="sqlite_wal_residue",
                                message=f"Non-empty SQLite WAL residue left on disk: {wal_path} ({wal_size} bytes)",
                                location=test_id,
                                details={
                                    "db_path": fs_path,
                                    "wal_path": wal_path,
                                    "wal_bytes": wal_size,
                                    "test_id": test_id,
                                },
                            )
                        )
            except OSError:
                continue

        if new_findings:
            with self._lock:
                self._findings.extend(new_findings)
        return new_findings

    @property
    def findings(self) -> list[SotaFinding]:
        with self._lock:
            return list(self._findings)

    def clear(self) -> None:
        with self._lock:
            self._tracked_conns.clear()
            self._tracked_paths.clear()
            self._findings.clear()


# ---------------------------------------------------------------------------
# 4. Zero-FP Filesystem Case-Mismatch Detector
# ---------------------------------------------------------------------------


class FsCaseMismatchDetector:
    """Zero-FP detector for path components whose casing differs from on-disk entries."""

    def __init__(self) -> None:
        self._lock = _orig.orig_Lock()
        self._findings: list[SotaFinding] = []

    def check_path(
        self, path: str | os.PathLike[str], *, loc: str = ""
    ) -> SotaFinding | None:
        """Walk path components from root/cwd and flag case mismatches against on-disk entries."""
        raw_obj = os.fspath(path)
        if isinstance(raw_obj, bytes):
            raw = os.fsdecode(raw_obj)
        else:
            raw = str(raw_obj)
        if not raw:
            return None

        if os.path.isabs(raw):
            abs_path = os.path.normpath(raw)
        else:
            abs_path = os.path.normpath(os.path.join(os.getcwd(), raw))

        drive, tail = os.path.splitdrive(abs_path)
        if tail.startswith(os.sep):
            current = f"{drive}{os.sep}"
            rel_tail = tail.lstrip(os.sep)
        else:
            current = drive or os.sep
            rel_tail = tail

        if not rel_tail:
            return None

        parts = [p for p in rel_tail.split(os.sep) if p and p != "."]
        for comp in parts:
            try:
                entries = _orig.orig_listdir(current)
            except OSError:
                return None

            if comp in entries:
                current = os.path.join(current, comp)
                continue

            comp_folded = comp.casefold()
            actual: str | None = None
            for entry in entries:
                if entry.casefold() == comp_folded:
                    actual = entry
                    break

            if actual is not None:
                finding = SotaFinding(
                    detector="fs_case_mismatch",
                    message=(
                        f"Path component case mismatch: requested {comp!r}, "
                        f"on-disk {actual!r} in {current}"
                    ),
                    location=loc,
                    details={
                        "requested": comp,
                        "actual": actual,
                        "parent": current,
                        "path": str(path),
                    },
                )
                with self._lock:
                    self._findings.append(finding)
                return finding

            # Component does not exist on disk yet (e.g. creating a new file) -> 0 FP.
            return None

        return None

    @property
    def findings(self) -> list[SotaFinding]:
        with self._lock:
            return list(self._findings)

    def clear(self) -> None:
        with self._lock:
            self._findings.clear()


# ---------------------------------------------------------------------------
# 5. Async Ecosystem Detectors & Guest-Clock Bridges
# ---------------------------------------------------------------------------


def _hashable_key(obj: Any) -> Any:
    try:
        hash(obj)
        return obj
    except TypeError:
        return id(obj)


class AsyncSessionConcurrencyGuard:
    """Detects concurrent operations on the same async DB session across distinct owners."""

    def __init__(self) -> None:
        self._lock = _orig.orig_Lock()
        self._active: dict[Any, dict[Any, tuple[Any, str, int]]] = {}
        self._findings: list[SotaFinding] = []

    def enter_op(
        self, session_id: Any, owner_id: Any, op_name: str = "execute"
    ) -> SotaFinding | None:
        key = _hashable_key(session_id)
        owner_key = _hashable_key(owner_id)
        with self._lock:
            owners = self._active.get(key)
            if owners is None:
                owners = {}
                self._active[key] = owners

            other_entry: tuple[Any, str, int] | None = None
            for ok, entry in owners.items():
                if ok != owner_key:
                    other_entry = entry
                    break

            existing = owners.get(owner_key)
            if existing is not None:
                orig_owner, orig_op, depth = existing
                owners[owner_key] = (orig_owner, orig_op, depth + 1)
            else:
                owners[owner_key] = (owner_id, op_name, 1)

            if other_entry is not None:
                active_owner, active_op, _ = other_entry
                finding = SotaFinding(
                    detector="sqlalchemy_concurrent_session",
                    message=(
                        f"Concurrent async session operation on {session_id!r}: "
                        f"{op_name!r} by {owner_id!r} while {active_op!r} is active by {active_owner!r}"
                    ),
                    location=str(op_name),
                    details={
                        "session_id": repr(session_id),
                        "owner_id": repr(owner_id),
                        "op_name": op_name,
                        "active_owner_id": repr(active_owner),
                        "active_op_name": active_op,
                    },
                )
                self._findings.append(finding)
                return finding

            return None

    def exit_op(self, session_id: Any, owner_id: Any) -> None:
        key = _hashable_key(session_id)
        owner_key = _hashable_key(owner_id)
        with self._lock:
            owners = self._active.get(key)
            if owners is None:
                return
            existing = owners.get(owner_key)
            if existing is None:
                return
            orig_owner, orig_op, depth = existing
            if depth <= 1:
                del owners[owner_key]
                if not owners:
                    del self._active[key]
            else:
                owners[owner_key] = (orig_owner, orig_op, depth - 1)

    @contextlib.contextmanager
    def guard_op(
        self, session_id: Any, owner_id: Any, op_name: str = "execute"
    ) -> Iterator[SotaFinding | None]:
        finding = self.enter_op(session_id, owner_id, op_name)
        try:
            yield finding
        finally:
            self.exit_op(session_id, owner_id)

    @property
    def findings(self) -> list[SotaFinding]:
        with self._lock:
            return list(self._findings)

    def clear(self) -> None:
        with self._lock:
            self._active.clear()
            self._findings.clear()


class BackgroundTasksTeardownDetector:
    """Detects FastAPI/Starlette-style background tasks still unfinished at teardown."""

    def __init__(self) -> None:
        self._lock = _orig.orig_Lock()
        self._pending: dict[str, str] = {}
        self._findings: list[SotaFinding] = []

    def register_task(self, task_id: str, name: str = "") -> None:
        with self._lock:
            self._pending[task_id] = name

    def mark_completed(self, task_id: str) -> None:
        with self._lock:
            self._pending.pop(task_id, None)

    def check_teardown(self, scope: str = "") -> list[SotaFinding]:
        with self._lock:
            unfinished = list(self._pending.items())
        new_findings: list[SotaFinding] = []
        for task_id, name in unfinished:
            label = name or task_id
            new_findings.append(
                SotaFinding(
                    detector="fastapi_background_task_teardown_race",
                    message=f"Background task {label!r} still pending at teardown ({scope or 'teardown'})",
                    location=scope,
                    details={"task_id": task_id, "name": name, "scope": scope},
                )
            )
        if new_findings:
            with self._lock:
                self._findings.extend(new_findings)
        return new_findings

    @property
    def findings(self) -> list[SotaFinding]:
        with self._lock:
            return list(self._findings)

    def clear(self) -> None:
        with self._lock:
            self._pending.clear()
            self._findings.clear()


class RedisPubSubRaceDetector:
    """Detects publishes to a pub/sub channel after subscribe but before confirmation."""

    def __init__(self) -> None:
        self._lock = _orig.orig_Lock()
        self._unconfirmed: dict[str, str] = {}
        self._confirmed: set[str] = set()
        self._findings: list[SotaFinding] = []

    def on_subscribe(self, channel: str, *, loc: str = "") -> None:
        with self._lock:
            if channel not in self._confirmed:
                self._unconfirmed[channel] = loc

    def on_subscribe_confirmed(self, channel: str) -> None:
        with self._lock:
            self._unconfirmed.pop(channel, None)
            self._confirmed.add(channel)

    def on_publish(self, channel: str, *, loc: str = "") -> SotaFinding | None:
        with self._lock:
            if channel not in self._unconfirmed:
                return None
            sub_loc = self._unconfirmed[channel]
            finding = SotaFinding(
                detector="redis_pubsub_unconfirmed_race",
                message=(
                    f"Published to channel {channel!r} before subscribe confirmation "
                    f"was received"
                ),
                location=loc or sub_loc,
                details={
                    "channel": channel,
                    "subscribe_location": sub_loc,
                    "publish_location": loc,
                },
            )
            self._findings.append(finding)
            return finding

    @property
    def findings(self) -> list[SotaFinding]:
        with self._lock:
            return list(self._findings)

    def reset(self) -> None:
        with self._lock:
            self._unconfirmed.clear()
            self._confirmed.clear()
            self._findings.clear()


class AsyncEcosystemDetectors:
    """Unified detector suite for async generators, unawaited coroutines, loops, and async ecosystem races."""

    def __init__(self) -> None:
        self._lock = _orig.orig_Lock()
        self._open_asyncgens: dict[int, tuple[weakref.ref[Any], str]] = {}
        self._prev_asyncgen_hooks: Any = None
        self._asyncgen_installed: bool = False
        self._prev_coro_depth: int | None = None
        self._findings: list[SotaFinding] = []
        self.session_guard = AsyncSessionConcurrencyGuard()
        self.background_tasks = BackgroundTasksTeardownDetector()
        self.redis_pubsub = RedisPubSubRaceDetector()

    def install_asyncgen_hooks(self) -> None:
        """Install sys.set_asyncgen_hooks to track live async generators."""
        with self._lock:
            if self._asyncgen_installed:
                return
            prev = sys.get_asyncgen_hooks()
            self._prev_asyncgen_hooks = prev
            prev_firstiter = prev.firstiter
            prev_finalizer = prev.finalizer
            self._asyncgen_installed = True

        def _firstiter(agen: Any) -> None:
            ag_id = id(agen)
            name = getattr(agen, "__qualname__", None) or getattr(agen, "__name__", None) or repr(agen)

            def _cleanup(_ref: Any, key: int = ag_id) -> None:
                with self._lock:
                    self._open_asyncgens.pop(key, None)

            with self._lock:
                self._open_asyncgens[ag_id] = (weakref.ref(agen, _cleanup), str(name))
            if prev_firstiter is not None:
                prev_firstiter(agen)

        def _finalizer(agen: Any) -> None:
            with self._lock:
                self._open_asyncgens.pop(id(agen), None)
            if prev_finalizer is not None:
                prev_finalizer(agen)

        sys.set_asyncgen_hooks(firstiter=_firstiter, finalizer=_finalizer)

    def uninstall_asyncgen_hooks(self) -> None:
        """Restore previous sys.set_asyncgen_hooks."""
        with self._lock:
            if not self._asyncgen_installed:
                return
            prev = self._prev_asyncgen_hooks
            self._prev_asyncgen_hooks = None
            self._asyncgen_installed = False
        if prev is not None:
            sys.set_asyncgen_hooks(firstiter=prev.firstiter, finalizer=prev.finalizer)
        else:
            sys.set_asyncgen_hooks(firstiter=None, finalizer=None)

    def check_unclosed_asyncgens(self) -> list[SotaFinding]:
        """Return findings for tracked async generators that remain open (ag_frame is not None)."""
        with self._lock:
            items = list(self._open_asyncgens.items())

        new_findings: list[SotaFinding] = []
        dead_keys: list[int] = []

        for ag_id, (ref, name) in items:
            ag = ref()
            if ag is None or getattr(ag, "ag_frame", None) is None:
                dead_keys.append(ag_id)
                continue
            qualname = getattr(ag, "__qualname__", name)
            new_findings.append(
                SotaFinding(
                    detector="unclosed_asyncgen",
                    message=f"Unclosed async generator: {qualname}",
                    location=str(qualname),
                    details={"name": str(name), "qualname": str(qualname)},
                )
            )

        with self._lock:
            for k in dead_keys:
                self._open_asyncgens.pop(k, None)
            self._findings.extend(new_findings)

        return new_findings

    def install_coroutine_tracking(self, depth: int = 8) -> None:
        """Enable coroutine origin tracking via sys.set_coroutine_origin_tracking_depth."""
        with self._lock:
            if self._prev_coro_depth is None:
                self._prev_coro_depth = sys.get_coroutine_origin_tracking_depth()
        sys.set_coroutine_origin_tracking_depth(max(0, int(depth)))

    def uninstall_coroutine_tracking(self) -> None:
        """Restore previous coroutine origin tracking depth."""
        with self._lock:
            prev = self._prev_coro_depth
            self._prev_coro_depth = None
        if prev is not None:
            sys.set_coroutine_origin_tracking_depth(prev)

    def record_unawaited_coroutine(
        self, coro_or_msg: Any, origin: Any = None
    ) -> SotaFinding:
        """Record an unawaited coroutine object or RuntimeWarning message."""
        if isinstance(coro_or_msg, str):
            msg = coro_or_msg
            name = msg
            coro_origin = origin
        else:
            name = (
                getattr(coro_or_msg, "__qualname__", None)
                or getattr(coro_or_msg, "__name__", None)
                or repr(coro_or_msg)
            )
            coro_origin = (
                origin if origin is not None else getattr(coro_or_msg, "cr_origin", None)
            )
            msg = f"Coroutine {name!r} was never awaited"

        loc = ""
        if isinstance(coro_origin, str):
            loc = coro_origin
        elif isinstance(coro_origin, (tuple, list)) and coro_origin:
            top = coro_origin[0]
            if isinstance(top, tuple) and len(top) >= 2:
                loc = f"{top[0]}:{top[1]}"

        finding = SotaFinding(
            detector="unawaited_coroutine",
            message=msg,
            location=loc,
            details={"name": str(name), "origin": repr(coro_origin) if coro_origin else ""},
        )
        with self._lock:
            self._findings.append(finding)
        return finding

    @contextlib.contextmanager
    def capture_unawaited_warnings(self) -> Iterator[list[SotaFinding]]:
        """Intercept RuntimeWarning: coroutine '...' was never awaited into SotaFinding entries."""
        captured: list[SotaFinding] = []
        with warnings.catch_warnings():
            warnings.filterwarnings(
                "always",
                message=r".*coroutine .* was never awaited.*",
                category=RuntimeWarning,
            )
            orig_showwarning = warnings.showwarning

            def _showwarning(
                message: Warning | str,
                category: type[Warning],
                filename: str,
                lineno: int,
                file: Any = None,
                line: str | None = None,
            ) -> None:
                msg_text = str(message)
                if issubclass(category, RuntimeWarning) and (
                    "coroutine" in msg_text and "was never awaited" in msg_text
                ):
                    captured.append(
                        self.record_unawaited_coroutine(
                            msg_text, origin=f"{filename}:{lineno}"
                        )
                    )
                    return
                orig_showwarning(message, category, filename, lineno, file=file, line=line)

            warnings.showwarning = _showwarning
            try:
                yield captured
            finally:
                gc.collect()
                warnings.showwarning = orig_showwarning

    def check_loop_affinity(
        self,
        obj: Any,
        expected_loop: Any,
        current_loop: Any,
        *,
        name: str = "",
    ) -> SotaFinding | None:
        """Flag usage of an async primitive across distinct event loop instances."""
        if (
            expected_loop is not None
            and current_loop is not None
            and expected_loop is not current_loop
        ):
            label = name or type(obj).__name__
            finding = SotaFinding(
                detector="cross_event_loop_affinity",
                message=(
                    f"Cross-event-loop access for {label!r}: "
                    f"current loop {id(current_loop)} != expected loop {id(expected_loop)}"
                ),
                location=label,
                details={
                    "name": label,
                    "object_type": type(obj).__name__,
                    "expected_loop_id": id(expected_loop),
                    "current_loop_id": id(current_loop),
                },
            )
            with self._lock:
                self._findings.append(finding)
            return finding
        return None

    @property
    def findings(self) -> list[SotaFinding]:
        with self._lock:
            own = list(self._findings)
        return (
            own
            + self.session_guard.findings
            + self.background_tasks.findings
            + self.redis_pubsub.findings
        )

    def clear(self) -> None:
        self.uninstall_asyncgen_hooks()
        self.uninstall_coroutine_tracking()
        with self._lock:
            self._open_asyncgens.clear()
            self._findings.clear()
        self.session_guard.clear()
        self.background_tasks.clear()
        self.redis_pubsub.reset()


class _YieldOnce:
    """Zero-dependency awaitable yielding control once to the active event loop."""

    def __await__(self) -> Iterator[None]:
        yield


class _BaseVirtualClockBridge:
    """Shared deterministic virtual-nanosecond clock state for async ecosystem bridges."""

    def __init__(self, initial_ns: int = 0, scheduler: Any | None = None) -> None:
        self._lock = _orig.orig_Lock()
        self._now_ns: int = max(0, int(initial_ns))
        self._scheduler = scheduler

    def current_time(self) -> float:
        if self._scheduler is not None and hasattr(self._scheduler, "virtual_time_ns"):
            return float(self._scheduler.virtual_time_ns) * 1e-9
        with self._lock:
            return float(self._now_ns) * 1e-9

    def advance(self, seconds: float) -> float:
        delta_ns = max(0, int(round(float(seconds) * 1_000_000_000)))
        if self._scheduler is not None and hasattr(self._scheduler, "virtual_time_ns"):
            if hasattr(self._scheduler, "advance_virtual_time_ns"):
                self._scheduler.advance_virtual_time_ns(delta_ns)
            else:
                self._scheduler.virtual_time_ns += delta_ns
            return float(self._scheduler.virtual_time_ns) * 1e-9
        with self._lock:
            self._now_ns += delta_ns
            return float(self._now_ns) * 1e-9


class UvloopClockBridge(_BaseVirtualClockBridge):
    """Deterministic virtual-clock bridge for uvloop-based asyncio runs."""

    async def sleep(self, seconds: float) -> None:
        self.advance(seconds)
        await _YieldOnce()


class TrioClockBridge(_BaseVirtualClockBridge):
    """Trio Clock-compatible deterministic virtual-clock bridge."""

    def __init__(self, initial_ns: int = 0, scheduler: Any | None = None) -> None:
        super().__init__(initial_ns=initial_ns, scheduler=scheduler)
        self._started = False

    def start_clock(self) -> None:
        with self._lock:
            self._started = True

    def deadline_to_sleep_time(self, deadline: float) -> float:
        return max(0.0, float(deadline) - self.current_time())


class AnyioClockBridge(_BaseVirtualClockBridge):
    """Deterministic virtual-clock bridge for AnyIO backends."""

    async def sleep(self, seconds: float) -> None:
        self.advance(seconds)
        await _YieldOnce()


# ---------------------------------------------------------------------------
# 6. Fixture & Mock Residue Tracker + ML Library Seeding
# ---------------------------------------------------------------------------


def _safe_repr(obj: Any) -> str:
    try:
        return repr(obj)
    except Exception:
        return f"<{type(obj).__name__}@{id(obj):#x}>"


def _is_mock_object(val: Any) -> bool:
    mod_name = getattr(type(val), "__module__", "") or ""
    return mod_name == "unittest.mock" or mod_name.startswith("unittest.mock.")


def _structural_snapshot(
    val: Any, depth: int = 0, seen: set[int] | None = None
) -> Any:
    """Capture a crash-safe structural snapshot for mutable fixture residue diffing."""
    if val is None or isinstance(val, (bool, int, float, str, bytes)):
        return (type(val).__name__, val)
    if depth >= 6:
        return (type(val).__name__, id(val))
    if seen is None:
        seen = set()
    obj_id = id(val)
    if obj_id in seen:
        return ("<cycle>", obj_id)
    seen.add(obj_id)
    try:
        if isinstance(val, dict):
            items = []
            for k, v in val.items():
                items.append((_safe_repr(k), _structural_snapshot(v, depth + 1, seen)))
            items.sort(key=lambda pair: pair[0])
            return ("dict", len(val), tuple(items))
        if isinstance(val, list):
            return ("list", len(val), tuple(_structural_snapshot(v, depth + 1, seen) for v in val))
        if isinstance(val, tuple):
            return ("tuple", len(val), tuple(_structural_snapshot(v, depth + 1, seen) for v in val))
        if isinstance(val, (set, frozenset)):
            snaps = [_structural_snapshot(v, depth + 1, seen) for v in val]
            snaps.sort(key=_safe_repr)
            return (type(val).__name__, len(val), tuple(snaps))
        try:
            attrs = vars(val)
        except TypeError:
            attrs = None
        if isinstance(attrs, dict):
            attr_items = sorted(
                (str(k), _structural_snapshot(v, depth + 1, seen))
                for k, v in attrs.items()
            )
            return (type(val).__qualname__, tuple(attr_items))
        return (type(val).__qualname__, _safe_repr(val))
    except Exception:
        return (type(val).__name__, obj_id)
    finally:
        seen.discard(obj_id)


class FixtureAndMockResidueTracker:
    """Snapshots sys.modules, active unittest.mock patches, and fixture values to attribute leaks."""

    def __init__(self) -> None:
        self._lock = _orig.orig_Lock()
        self._findings: list[SotaFinding] = []

    def snapshot(
        self,
        *,
        fixture_values: dict[str, Any] | None = None,
        watched_objects: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Capture sys.modules, active unittest.mock patches, watched attributes, and fixtures."""
        modules_snap = {name: id(mod) for name, mod in list(sys.modules.items())}

        mock_mod = sys.modules.get("unittest.mock")
        patch_cls = getattr(mock_mod, "_patch", None)
        active_raw = getattr(patch_cls, "_active_patches", None) or ()
        active_patches: dict[int, str] = {}
        for p in list(active_raw):
            target = getattr(p, "target", "?")
            attribute = getattr(p, "attribute", "?")
            active_patches[id(p)] = f"{_safe_repr(target)}.{attribute}"

        watched_snap: dict[str, dict[str, tuple[int, bool]]] = {}
        for obj_key, obj in (watched_objects or {}).items():
            attr_map: dict[str, tuple[int, bool]] = {}
            try:
                raw_attrs = vars(obj)
            except TypeError:
                raw_attrs = {}
            for attr_name, attr_val in list(raw_attrs.items()):
                attr_map[str(attr_name)] = (id(attr_val), _is_mock_object(attr_val))
            watched_snap[str(obj_key)] = attr_map

        fixtures_snap: dict[str, Any] = {}
        for fix_name, fix_val in (fixture_values or {}).items():
            fixtures_snap[str(fix_name)] = _structural_snapshot(fix_val)

        return {
            "modules": modules_snap,
            "active_patches": active_patches,
            "watched_objects": watched_snap,
            "fixtures": fixtures_snap,
        }

    def diff_and_attribute(
        self,
        before: dict[str, Any],
        after: dict[str, Any],
        *,
        polluter_nodeid: str,
    ) -> list[SotaFinding]:
        """Diff two snapshots and attribute fixture, sys.modules, and mock residue to polluter_nodeid."""
        new_findings: list[SotaFinding] = []

        # 1. Fixture value mutations
        before_fix = before.get("fixtures", {})
        after_fix = after.get("fixtures", {})
        for fix_name in sorted(set(before_fix.keys()) | set(after_fix.keys())):
            if before_fix.get(fix_name) != after_fix.get(fix_name):
                new_findings.append(
                    SotaFinding(
                        detector="fixture_residue",
                        message=f"Fixture {fix_name!r} mutated by {polluter_nodeid}",
                        location=polluter_nodeid,
                        details={"fixture": fix_name, "polluter_nodeid": polluter_nodeid},
                    )
                )

        # 2. sys.modules residue
        before_mods = before.get("modules", {})
        after_mods = after.get("modules", {})
        added_mods = sorted(after_mods.keys() - before_mods.keys())
        removed_mods = sorted(before_mods.keys() - after_mods.keys())
        replaced_mods = sorted(
            k for k in (before_mods.keys() & after_mods.keys()) if before_mods[k] != after_mods[k]
        )
        if added_mods or removed_mods or replaced_mods:
            new_findings.append(
                SotaFinding(
                    detector="sys_modules_residue",
                    message=(
                        f"sys.modules modified by {polluter_nodeid}: "
                        f"added={len(added_mods)} removed={len(removed_mods)} replaced={len(replaced_mods)}"
                    ),
                    location=polluter_nodeid,
                    details={
                        "added": added_mods,
                        "removed": removed_mods,
                        "replaced": replaced_mods,
                        "polluter_nodeid": polluter_nodeid,
                    },
                )
            )

        # 3. Active unittest.mock._patch and watched-object attribute patches
        before_patches = before.get("active_patches", {})
        after_patches = after.get("active_patches", {})
        leaked_patch_ids = sorted(after_patches.keys() - before_patches.keys())
        for pid in leaked_patch_ids:
            desc = after_patches[pid]
            new_findings.append(
                SotaFinding(
                    detector="mock_residue",
                    message=f"Active unittest.mock patch {desc!r} leaked by {polluter_nodeid}",
                    location=polluter_nodeid,
                    details={"patch": desc, "polluter_nodeid": polluter_nodeid},
                )
            )

        before_watched = before.get("watched_objects", {})
        after_watched = after.get("watched_objects", {})
        for obj_key in sorted(before_watched.keys() & after_watched.keys()):
            b_attrs = before_watched[obj_key]
            a_attrs = after_watched[obj_key]
            for attr_name in sorted(set(b_attrs.keys()) | set(a_attrs.keys())):
                b_entry = b_attrs.get(attr_name)
                a_entry = a_attrs.get(attr_name)
                if b_entry == a_entry:
                    continue
                if (a_entry is not None and a_entry[1]) or (
                    b_entry is not None and b_entry[1]
                ) or (b_entry != a_entry):
                    new_findings.append(
                        SotaFinding(
                            detector="mock_residue",
                            message=(
                                f"Patched/mutated attribute {obj_key}.{attr_name} "
                                f"left behind by {polluter_nodeid}"
                            ),
                            location=polluter_nodeid,
                            details={
                                "object": obj_key,
                                "attribute": attr_name,
                                "polluter_nodeid": polluter_nodeid,
                            },
                        )
                    )

        if new_findings:
            with self._lock:
                self._findings.extend(new_findings)
        return new_findings

    @property
    def findings(self) -> list[SotaFinding]:
        with self._lock:
            return list(self._findings)

    def clear(self) -> None:
        with self._lock:
            self._findings.clear()


def seed_ml_libraries(seed: int, *, pin_threads: bool = True) -> dict[str, Any]:
    """Deterministically seed installed ML/data libraries and optionally pin BLAS/OpenMP threads."""
    seed_int = int(seed)
    seed_u32 = seed_int & 0xFFFFFFFF
    seeded: list[str] = []

    try:
        import numpy as _np  # type: ignore[import-not-found]

        _np.random.seed(seed_u32)
        seeded.append("numpy")
    except Exception:
        pass

    try:
        import torch as _torch  # type: ignore[import-not-found]

        _torch.manual_seed(seed_int)
        cuda = getattr(_torch, "cuda", None)
        if cuda is not None and callable(getattr(cuda, "is_available", None)) and cuda.is_available():
            cuda.manual_seed_all(seed_int)
        seeded.append("torch")
    except Exception:
        pass

    try:
        import polars as _pl  # type: ignore[import-not-found]

        if callable(getattr(_pl, "set_random_seed", None)):
            _pl.set_random_seed(seed_u32)
        seeded.append("polars")
    except Exception:
        pass

    try:
        import hypothesis as _hypothesis  # type: ignore[import-not-found]

        if callable(getattr(_hypothesis, "register_random", None)):
            _hypothesis.register_random(_orig.orig_Random(seed_u32))
        seeded.append("hypothesis")
    except Exception:
        pass

    thread_env: dict[str, str] = {}
    if pin_threads:
        thread_env = {
            "OMP_NUM_THREADS": "1",
            "OPENBLAS_NUM_THREADS": "1",
            "MKL_NUM_THREADS": "1",
            "NUMEXPR_NUM_THREADS": "1",
            "POLARS_MAX_THREADS": "1",
            "TOKENIZERS_PARALLELISM": "false",
        }
        for key, val in thread_env.items():
            os.environ[key] = val

    return {"seed": seed_int, "seeded": seeded, "thread_env": thread_env}


# ---------------------------------------------------------------------------
# 7. Opt-In Boundary Chaos & Deterministic uuid.uuid7
# ---------------------------------------------------------------------------

_DEFAULT_UUID7_TS_MS = 1_700_000_000_000


def deterministic_uuid7(
    timestamp_ms: int | None = None,
    rand_bits_fn: Callable[[int], int] | None = None,
    *,
    seed: int = 0,
) -> uuid.UUID:
    """Construct a deterministic RFC 9562 UUIDv7 (48-bit ts_ms + ver=7 + 12-bit rand_a + var=10 + 62-bit rand_b)."""
    ts_ms = (
        _DEFAULT_UUID7_TS_MS
        if timestamp_ms is None
        else (int(timestamp_ms) & 0xFFFFFFFFFFFF)
    )
    if rand_bits_fn is None:
        prng = SplitMix64(int(seed) ^ 0x5555494437534545)
        rand_a = prng.next_u64() & 0xFFF
        rand_b = prng.next_u64() & ((1 << 62) - 1)
    else:
        rand_a = int(rand_bits_fn(12)) & 0xFFF
        rand_b = int(rand_bits_fn(62)) & ((1 << 62) - 1)

    value = (
        (ts_ms << 80)
        | (0x7 << 76)
        | (rand_a << 64)
        | (0b10 << 62)
        | rand_b
    )
    return uuid.UUID(int=value)


class TimezoneChaosController:
    """Deterministic TZ environment chaos controller across extreme/fractional/DST timezones."""

    TIMEZONES: tuple[str, ...] = (
        "UTC",
        "Pacific/Kiritimati",
        "Pacific/Niue",
        "Asia/Kathmandu",
        "America/New_York",
        "Australia/Lord_Howe",
        "Europe/Berlin",
    )

    def __init__(self) -> None:
        self._lock = _orig.orig_Lock()
        self._saved: tuple[bool, str | None] | None = None
        self.active_timezone: str | None = None

    @staticmethod
    def pick_timezone(seed: int) -> str:
        prng = SplitMix64(int(seed) ^ 0x545A4348414F5301)
        idx = prng.next_bound(len(TimezoneChaosController.TIMEZONES))
        return TimezoneChaosController.TIMEZONES[idx]

    def apply(self, seed: int) -> str:
        tz = self.pick_timezone(seed)
        with self._lock:
            if self._saved is None:
                self._saved = ("TZ" in os.environ, os.environ.get("TZ"))
            os.environ["TZ"] = tz
            if hasattr(time, "tzset"):
                time.tzset()
            self.active_timezone = tz
        return tz

    def restore(self) -> None:
        with self._lock:
            self.active_timezone = None
            if self._saved is None:
                return
            had_tz, prev_tz = self._saved
            self._saved = None
            if had_tz and prev_tz is not None:
                os.environ["TZ"] = prev_tz
            else:
                os.environ.pop("TZ", None)
            if hasattr(time, "tzset"):
                time.tzset()


class LocaleChaosController:
    """Deterministic locale chaos controller covering C/POSIX/comma-decimal/Turkish-I profiles."""

    LOCALES: tuple[str, ...] = (
        "C",
        "POSIX",
        "en_US.UTF-8",
        "de_DE.UTF-8",
        "tr_TR.UTF-8",
        "fr_FR.UTF-8",
    )
    _DECIMAL_SEPARATORS: dict[str, str] = {
        "C": ".",
        "POSIX": ".",
        "en_US.UTF-8": ".",
        "de_DE.UTF-8": ",",
        "tr_TR.UTF-8": ",",
        "fr_FR.UTF-8": ",",
    }

    def __init__(self) -> None:
        self._lock = _orig.orig_Lock()
        self._saved_locale: str | None = None
        self._saved_env: tuple[bool, str | None] | None = None
        self.active_locale: str | None = None

    @staticmethod
    def pick_locale(seed: int) -> str:
        prng = SplitMix64(int(seed) ^ 0x4C4F43414C454348)
        idx = prng.next_bound(len(LocaleChaosController.LOCALES))
        return LocaleChaosController.LOCALES[idx]

    @staticmethod
    def decimal_separator(loc: str) -> str:
        if loc in LocaleChaosController._DECIMAL_SEPARATORS:
            return LocaleChaosController._DECIMAL_SEPARATORS[loc]
        if loc.startswith(("de_", "fr_", "tr_")):
            return ","
        return "."

    def apply(self, seed: int) -> str:
        loc = self.pick_locale(seed)
        with self._lock:
            if self._saved_locale is None:
                try:
                    self._saved_locale = _locale.setlocale(_locale.LC_ALL, None)
                except _locale.Error:
                    self._saved_locale = "C"
            if self._saved_env is None:
                self._saved_env = ("LC_ALL" in os.environ, os.environ.get("LC_ALL"))
            os.environ["LC_ALL"] = loc
            try:
                _locale.setlocale(_locale.LC_ALL, loc)
            except _locale.Error:
                if loc.endswith(".UTF-8"):
                    try:
                        _locale.setlocale(_locale.LC_ALL, loc[:-6] + ".utf8")
                    except _locale.Error:
                        pass
            self.active_locale = loc
        return loc

    def restore(self) -> None:
        with self._lock:
            saved = self._saved_locale
            self._saved_locale = None
            saved_env = self._saved_env
            self._saved_env = None
            self.active_locale = None
            if saved is not None:
                try:
                    _locale.setlocale(_locale.LC_ALL, saved)
                except _locale.Error:
                    pass
            if saved_env is not None:
                had_lc, prev_lc = saved_env
                if had_lc and prev_lc is not None:
                    os.environ["LC_ALL"] = prev_lc
                else:
                    os.environ.pop("LC_ALL", None)


class _ChaosFileWrapper:
    """Transparent file proxy injecting deterministic short reads and short writes."""

    def __init__(self, fp: Any, controller: FsChaosController) -> None:
        self._fp = fp
        self._ctrl = controller

    def read(self, size: int = -1) -> Any:
        if size is not None and size > 1:
            capped = self._ctrl.cap_read(size)
            return self._fp.read(capped)
        return self._fp.read(size)

    def write(self, data: Any) -> int:
        n = len(data)
        if n > 1:
            capped = self._ctrl.cap_write(n)
            if capped < n:
                return self._fp.write(data[:capped])
        return self._fp.write(data)

    def __enter__(self) -> _ChaosFileWrapper:
        self._fp.__enter__()
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> Any:
        return self._fp.__exit__(exc_type, exc_val, exc_tb)

    def __iter__(self) -> Iterator[Any]:
        return iter(self._fp)

    def __next__(self) -> Any:
        return next(self._fp)

    def __getattr__(self, name: str) -> Any:
        return getattr(self._fp, name)


class FsChaosController:
    """Deterministic short-read and short-write chaos controller."""

    def __init__(self, seed: int = 0, *, active: bool = True) -> None:
        self._seed = int(seed)
        self._prng = SplitMix64(self._seed ^ 0x46534348414F5301)
        self._lock = _orig.orig_Lock()
        self._active = bool(active)
        self._step = 0

    def _cap(self, requested: int) -> int:
        if not self._active or requested <= 1:
            return requested
        with self._lock:
            self._step += 1
            if self._step == 1 or self._prng.next_bound(2) == 0:
                return 1 + self._prng.next_bound(requested - 1)
            return requested

    def cap_read(self, requested: int) -> int:
        """Return deterministic 1 <= n < requested on chaos steps, else requested."""
        return self._cap(int(requested))

    def cap_write(self, requested: int) -> int:
        """Return deterministic 1 <= n < requested on chaos steps, else requested."""
        return self._cap(int(requested))

    def wrap_file(self, fp: Any) -> Any:
        """Wrap file-like object to apply deterministic short reads and writes."""
        if isinstance(fp, _ChaosFileWrapper):
            return fp
        return _ChaosFileWrapper(fp, self)


class DnsChaosController:
    """Deterministic getaddrinfo result-order permutation and transient error injector."""

    def __init__(self, seed: int = 0) -> None:
        self._seed = int(seed)
        self._prng = SplitMix64(self._seed ^ 0x444E534348414F53)
        self._lock = _orig.orig_Lock()
        self._step = 0

    def perturb_getaddrinfo(
        self,
        host: Any,
        port: Any,
        results: list[Any],
        *,
        inject_transient_error: bool = False,
    ) -> list[Any]:
        """Deterministically reorder DNS getaddrinfo results or inject transient gaierror."""
        with self._lock:
            self._step += 1
            if inject_transient_error:
                raise socket.gaierror(
                    socket.EAI_AGAIN,
                    f"Temporary failure in name resolution (host={host!r}, port={port!r}, step={self._step})",
                )
            out = list(results)
            if len(out) <= 1:
                return out
            for i in range(len(out) - 1, 0, -1):
                j = self._prng.next_bound(i + 1)
                out[i], out[j] = out[j], out[i]
            return out


def _import_capsule_v2_symbols() -> tuple[Any, Any, Any, Callable[[], Any] | None]:
    """Lazily resolve WireFrame, WireProtocol, WireDirection, and active recorder."""
    try:
        from . import capsule_v2 as _cv2

        return (
            _cv2.WireFrame,
            _cv2.WireProtocol,
            _cv2.WireDirection,
            getattr(_cv2, "get_active_capsule_recorder", None),
        )
    except ImportError:
        return (
            _FallbackWireFrame,
            _FallbackWireProtocol,
            _FallbackWireDirection,
            None,
        )


def _normalize_wire_enum(value: Any, enum_cls: Any, default_name: str) -> Any:
    if value is None:
        for candidate in (default_name, default_name.upper(), default_name.capitalize()):
            if hasattr(enum_cls, candidate):
                return getattr(enum_cls, candidate)
        return next(iter(enum_cls))
    if isinstance(value, enum_cls):
        return value
    if isinstance(value, int):
        try:
            return enum_cls(value)
        except ValueError:
            return value
    if isinstance(value, str):
        norm = value.strip()
        for candidate in (norm, norm.upper(), norm.lower(), norm.capitalize()):
            if hasattr(enum_cls, candidate):
                return getattr(enum_cls, candidate)
        norm_folded = norm.lower().replace("_", "")
        for member in enum_cls:
            if member.name.lower().replace("_", "") == norm_folded:
                return member
    return value


def _protocol_key(proto: Any) -> str:
    if hasattr(proto, "name"):
        return str(proto.name).lower().replace("_", "")
    if isinstance(proto, int):
        mapping = {1: "tcp", 2: "http", 3: "grpc", 4: "jdbc", 5: "dbapi2"}
        return mapping.get(proto, str(proto))
    return str(proto).lower().replace("_", "")


def _is_inbound_direction(direction: Any) -> bool:
    if direction is None:
        return True
    if hasattr(direction, "name"):
        return str(direction.name).lower() in ("inbound", "inbound_peek", "peek")
    if isinstance(direction, int):
        return direction == 1
    return str(direction).strip().lower() in ("inbound", "inbound_peek", "peek")


def _is_peek_frame(frame: Any) -> bool:
    if bool(getattr(frame, "peek", False) or getattr(frame, "is_peek", False)):
        return True
    direction = getattr(frame, "direction", None)
    if isinstance(direction, str):
        return direction.strip().lower() in ("inbound_peek", "peek")
    return False


_VALID_WIRE_OUTCOMES = frozenset(("data", "eof", "would_block", "timeout"))


def _normalize_wire_outcome(raw: Any) -> str:
    if raw is None:
        return "data"
    if isinstance(raw, int) and not isinstance(raw, bool):
        mapping = {0: "data", 1: "eof", 2: "would_block", 3: "timeout"}
        if raw in mapping:
            return mapping[raw]
        raise ValueError(f"invalid WireFrame outcome code: {raw!r}")
    if isinstance(raw, str):
        key = raw.strip().lower().replace("-", "_")
        if key in ("wouldblock", "eagain", "ewouldblock", "blockingioerror"):
            return "would_block"
        if key in _VALID_WIRE_OUTCOMES:
            return key
    raise ValueError(f"invalid WireFrame outcome: {raw!r}")


def _frame_outcome(frame: Any) -> str:
    return _normalize_wire_outcome(getattr(frame, "outcome", "data"))


def _safe_socket_fileno(sock: Any) -> int | None:
    if isinstance(sock, int) and not isinstance(sock, bool):
        return sock
    fileno_fn = getattr(sock, "fileno", None)
    if callable(fileno_fn):
        try:
            fd = fileno_fn()
            if isinstance(fd, int) and not isinstance(fd, bool) and fd >= 0:
                return fd
        except (OSError, ValueError, TypeError):
            return None
    return None


def _validate_wire_byte_list(raw: Any, *, field_name: str = "payloadBytes") -> bytes:
    try:
        from .capsule_v2 import validate_wire_byte_list

        return validate_wire_byte_list(raw, field_name=field_name)
    except ImportError:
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


def _decode_wire_payload(item: dict[str, Any]) -> bytes:
    if item.get("payload_bytes") is not None:
        raw = item["payload_bytes"]
        if isinstance(raw, (bytes, bytearray, memoryview)):
            return bytes(raw)
        if isinstance(raw, str):
            return raw.encode("utf-8")
        return _validate_wire_byte_list(raw, field_name="payload_bytes")
    if item.get("payloadBytes") is not None:
        return _validate_wire_byte_list(item["payloadBytes"], field_name="payloadBytes")
    b64_val = item.get("payload_b64")
    if b64_val is None:
        b64_val = item.get("payloadB64")
    if b64_val is not None:
        if isinstance(b64_val, (bytes, bytearray, memoryview)):
            return base64.b64decode(bytes(b64_val))
        return base64.b64decode(str(b64_val))
    hex_val = item.get("payload_hex")
    if hex_val is None:
        hex_val = item.get("payloadHex")
    if hex_val is not None:
        return bytes.fromhex(str(hex_val))
    if item.get("payload") is not None:
        raw = item["payload"]
        if isinstance(raw, (bytes, bytearray, memoryview)):
            return bytes(raw)
        if isinstance(raw, str):
            return raw.encode("utf-8")
        return _validate_wire_byte_list(raw, field_name="payload")
    return b""


def _normalize_wire_frame(item: Any) -> Any:
    if not isinstance(item, dict) and hasattr(item, "payload_bytes"):
        return item
    if isinstance(item, dict):
        wire_frame_cls, wire_proto_cls, wire_dir_cls, _ = _import_capsule_v2_symbols()
        raw_cid = item.get("conn_id", item.get("connId", 0))
        cid = 0 if raw_cid is None else int(raw_cid)
        proto = _normalize_wire_enum(item.get("protocol"), wire_proto_cls, "TCP")
        raw_dir = item.get("direction")
        dir_peek = isinstance(raw_dir, str) and raw_dir.strip().lower() in ("inbound_peek", "peek")
        direction = _normalize_wire_enum(
            "INBOUND" if dir_peek else raw_dir, wire_dir_cls, "INBOUND"
        )
        raw_seq = item.get("seq", 0)
        seq = 0 if raw_seq is None else int(raw_seq)
        payload = _decode_wire_payload(item)
        is_peek = bool(
            dir_peek
            or item.get("peek", item.get("is_peek", item.get("isPeek", False)))
        )
        outcome = _normalize_wire_outcome(item.get("outcome", "data"))
        return wire_frame_cls(
            conn_id=cid,
            protocol=proto,
            direction=direction,
            seq=seq,
            payload_bytes=payload,
            peek=is_peek,
            outcome=outcome,
        )
    raise TypeError(f"Unsupported wire frame entry: {type(item).__name__}")


def _validate_complete_wire_history(
    truncated: Any,
    dropped: Any,
    source_desc: str,
) -> None:
    if dropped is None:
        dropped_count = 0
    elif isinstance(dropped, bool) or not isinstance(dropped, int) or dropped < 0:
        raise ValueError(
            f"{source_desc} has invalid wireFramesDropped value: {dropped!r}"
        )
    else:
        dropped_count = dropped
    if bool(truncated) or dropped_count > 0:
        detail = f" ({dropped_count} wire frames dropped)" if dropped_count > 0 else ""
        raise ValueError(
            f"Incomplete wire capture in {source_desc}{detail}: full net_replay requires an untruncated wire history"
        )


def load_net_replay_frames(source: Any) -> list[Any]:
    """Load and normalize WireFrame objects from a CapsuleV2 binary, JSON file, or frame list."""
    if source is None:
        return []
    from .capsule_v2 import CapsuleV2

    if isinstance(source, CapsuleV2):
        _validate_complete_wire_history(
            source.wire_frames_truncated,
            source.wire_frames_dropped,
            "CapsuleV2",
        )
        return list(source.wire_frames)
    if isinstance(source, (str, Path, os.PathLike)):
        path = Path(source)
        raw = path.read_bytes()
        if path.suffix.lower() == ".json" or raw.lstrip()[:1] in (b"{", b"["):
            parsed = json.loads(raw.decode("utf-8"))
            if isinstance(parsed, dict):
                trunc_val = (
                    parsed["wireFramesTruncated"]
                    if "wireFramesTruncated" in parsed
                    else parsed.get("wire_frames_truncated", False)
                )
                drop_val = (
                    parsed["wireFramesDropped"]
                    if "wireFramesDropped" in parsed
                    else parsed.get("wire_frames_dropped", 0)
                )
                _validate_complete_wire_history(
                    trunc_val, drop_val, f"JSON replay file {path}"
                )
                raw_items: Any = None
                for key in ("wireFrames", "wire_frames", "frames"):
                    if key in parsed:
                        raw_items = parsed[key]
                        break
                if raw_items is None:
                    raise ValueError(
                        f"JSON replay file {path} missing 'wireFrames', 'wire_frames', or 'frames'"
                    )
            elif isinstance(parsed, list):
                raw_items = parsed
            else:
                raise ValueError(
                    f"JSON replay file {path} must decode to a list or object"
                )
            return [_normalize_wire_frame(item) for item in raw_items]
        cap = CapsuleV2.decode_binary(raw)
        _validate_complete_wire_history(
            cap.wire_frames_truncated,
            cap.wire_frames_dropped,
            f"capsule file {path}",
        )
        return list(cap.wire_frames)
    if isinstance(source, (list, tuple)):
        return [_normalize_wire_frame(item) for item in source]
    if isinstance(source, dict):
        trunc_val = (
            source["wireFramesTruncated"]
            if "wireFramesTruncated" in source
            else source.get("wire_frames_truncated", False)
        )
        drop_val = (
            source["wireFramesDropped"]
            if "wireFramesDropped" in source
            else source.get("wire_frames_dropped", 0)
        )
        _validate_complete_wire_history(trunc_val, drop_val, "replay frame dict")
        for key in ("wireFrames", "wire_frames", "frames"):
            if key in source and isinstance(source[key], (list, tuple)):
                return [_normalize_wire_frame(item) for item in source[key]]
        return [_normalize_wire_frame(source)]
    raise TypeError(f"Unsupported replay frame source: {type(source).__name__}")


def _has_open_io_refs(sock: Any) -> bool:
    io_refs = getattr(sock, "_io_refs", 0)
    return isinstance(io_refs, int) and not isinstance(io_refs, bool) and io_refs > 0


def _is_socket_closed(sock: Any) -> bool:
    if getattr(sock, "_closed", False) and not _has_open_io_refs(sock):
        return True
    fileno_fn = getattr(sock, "fileno", None)
    if callable(fileno_fn):
        try:
            return fileno_fn() == -1
        except OSError:
            return True
    return False


class NetReplayDivergenceError(ValueError):
    """Raised when net_replay outbound traffic diverges from recorded WireFrames."""


def validate_recv_into_args(buffer: Any, nbytes: int = 0) -> int:
    """Validate recv_into(buffer, nbytes) arguments and return effective byte count."""
    raw_view = memoryview(buffer)
    try:
        if raw_view.readonly or not raw_view.c_contiguous:
            raise TypeError(
                f"recv_into() argument 1 must be read-write bytes-like object, not {type(buffer).__name__}"
            )
        req = operator.index(nbytes)
        if req < 0:
            raise ValueError("negative buffersize in recv_into")
        with raw_view.cast("B") as byte_view:
            capacity = byte_view.nbytes
    finally:
        raw_view.release()
    if req > capacity:
        raise ValueError("buffer too small for requested bytes")
    return capacity if req == 0 else req


def _is_unwinding_exception() -> bool:
    if sys.exc_info()[1] is not None:
        return True
    try:
        frame: Any = sys._getframe(1)
    except Exception:
        return False
    for _ in range(8):
        if frame is None:
            break
        if frame.f_code.co_name == "__exit__":
            f_locals = frame.f_locals
            if (
                f_locals.get("exc_val") is not None
                or f_locals.get("orig_exc") is not None
                or f_locals.get("exc_type") is not None
            ):
                return True
        frame = frame.f_back
    return False


_NON_WEAKREF_SENTINEL = object()


class WireFrameNetController:
    """Thread-safe recorder and replayer for capsule_v2 WireFrame payloads."""

    def __init__(self) -> None:
        self._lock = _orig.orig_Lock()
        self._recorded: list[Any] = []
        self._seq_by_conn: dict[int, int] = {}
        self._replay_frames: list[Any] = []
        self._replay_consumed: set[int] = set()
        self._conn_replay_cursors: dict[int, int] = {}
        self._replay_loaded: bool = False
        self._sock_refs: dict[int, Any] = {}
        self._conn_id_by_sock: dict[int, int] = {}
        self._next_conn_ordinal: int = 1
        self._virtual_conns: dict[int, tuple[int, Any, Any]] = {}
        self._pending_endpoints: dict[int, tuple[Any, Any]] = {}
        self._virtual_proto_filters: dict[int, str | None] = {}
        self._pinned_conn_ids: set[int] = set()
        self._recv_buffers: dict[int, bytearray] = {}
        self._send_buffers: dict[int, bytearray] = {}
        self._send_frame_queues: dict[int, collections.deque[list[int]]] = {}
        self._outbound_loaded: set[int] = set()
        self._outbound_completed: set[int] = set()
        self._failed_outbound_conns: set[int] = set()
        self._deferred_outbound_mismatches: list[tuple[str, str, str]] = []
        self._replay_sent: list[tuple[int, Any, bytes]] = []
        self._closed_socks: dict[int, Any] = {}
        self._eof_socks: set[int] = set()
        self._fd_to_sock_key: dict[int, int] = {}
        self._sock_key_to_fd: dict[int, int] = {}
        self._allow_unrecorded_outbound: bool = False

    def record(
        self,
        conn_id: int,
        protocol: Any,
        direction: Any,
        payload_bytes: bytes,
        *,
        peek: bool = False,
        outcome: str = "data",
    ) -> Any:
        """Record a WireFrame and optionally forward it to the active capsule recorder."""
        wire_frame_cls, wire_proto_cls, wire_dir_cls, get_recorder_fn = (
            _import_capsule_v2_symbols()
        )
        norm_proto = _normalize_wire_enum(protocol, wire_proto_cls, "TCP")
        dir_peek = (
            isinstance(direction, str)
            and direction.strip().lower() in ("inbound_peek", "peek")
        )
        is_peek = bool(peek or dir_peek)
        norm_dir = _normalize_wire_enum(
            "INBOUND" if dir_peek else direction, wire_dir_cls, "OUTBOUND"
        )
        norm_outcome = _normalize_wire_outcome(outcome)
        cid = int(conn_id)
        payload = bytes(payload_bytes)

        with self._lock:
            seq = self._seq_by_conn.get(cid, 0)
            self._seq_by_conn[cid] = seq + 1
            try:
                frame = wire_frame_cls(
                    conn_id=cid,
                    protocol=norm_proto,
                    direction=norm_dir,
                    seq=seq,
                    payload_bytes=payload,
                    peek=is_peek,
                    outcome=norm_outcome,
                )
            except TypeError:
                frame = wire_frame_cls(
                    conn_id=cid,
                    protocol=norm_proto,
                    direction=norm_dir,
                    seq=seq,
                    payload_bytes=payload,
                    peek=is_peek,
                )
            self._recorded.append(frame)

        if get_recorder_fn is not None:
            recorder = get_recorder_fn()
            if recorder is not None:
                if callable(getattr(recorder, "record_wire_frame", None)):
                    try:
                        recorder.record_wire_frame(
                            cid,
                            norm_proto,
                            norm_dir,
                            payload,
                            seq=seq,
                            peek=is_peek,
                            outcome=norm_outcome,
                        )
                    except TypeError:
                        try:
                            recorder.record_wire_frame(
                                cid, norm_proto, norm_dir, payload, seq=seq, peek=is_peek
                            )
                        except TypeError:
                            recorder.record_wire_frame(
                                cid, norm_proto, norm_dir, payload, seq=seq
                            )
                elif callable(getattr(recorder, "add_wire_frame", None)):
                    recorder.add_wire_frame(frame)

        return frame

    @property
    def recorded_frames(self) -> list[Any]:
        with self._lock:
            return list(self._recorded)

    @property
    def has_replay_frames(self) -> bool:
        with self._lock:
            return bool(self._replay_frames)

    @property
    def has_replay_session(self) -> bool:
        with self._lock:
            return self._replay_loaded

    @property
    def is_replay_ready(self) -> bool:
        with self._lock:
            return self._replay_loaded

    def load_replay_frames(
        self,
        frames: Any,
        *,
        truncated: bool = False,
        dropped_count: int = 0,
        allow_unrecorded_outbound: bool = False,
    ) -> None:
        """Load recorded WireFrame sequence for deterministic inbound payload replay."""
        _validate_complete_wire_history(truncated, dropped_count, "replay frames")
        normalized = load_net_replay_frames(frames) if frames is not None else []
        with self._lock:
            self._replay_frames = normalized
            self._replay_consumed.clear()
            self._conn_replay_cursors.clear()
            self._replay_loaded = True
            self._sock_refs.clear()
            self._conn_id_by_sock.clear()
            self._next_conn_ordinal = 1
            self._virtual_conns.clear()
            self._pending_endpoints.clear()
            self._virtual_proto_filters.clear()
            self._pinned_conn_ids.clear()
            self._recv_buffers.clear()
            self._send_buffers.clear()
            self._send_frame_queues.clear()
            self._outbound_loaded.clear()
            self._outbound_completed.clear()
            self._failed_outbound_conns.clear()
            self._deferred_outbound_mismatches.clear()
            self._replay_sent.clear()
            self._closed_socks.clear()
            self._eof_socks.clear()
            self._fd_to_sock_key.clear()
            self._sock_key_to_fd.clear()
            self._allow_unrecorded_outbound = bool(allow_unrecorded_outbound)

    def _purge_sock_key_locked(self, sock_key: int) -> None:
        self._sock_refs.pop(sock_key, None)
        self._closed_socks.pop(sock_key, None)
        self._pending_endpoints.pop(sock_key, None)
        self._conn_id_by_sock.pop(sock_key, None)
        self._virtual_conns.pop(sock_key, None)
        self._virtual_proto_filters.pop(sock_key, None)
        self._recv_buffers.pop(sock_key, None)
        self._send_buffers.pop(sock_key, None)
        self._send_frame_queues.pop(sock_key, None)
        self._eof_socks.discard(sock_key)
        mapped_fd = self._sock_key_to_fd.pop(sock_key, None)
        if mapped_fd is not None and self._fd_to_sock_key.get(mapped_fd) == sock_key:
            self._fd_to_sock_key.pop(mapped_fd, None)

    def _on_sock_finalized(self, sock_key: int, expected_ref: Any) -> None:
        with self._lock:
            if self._sock_refs.get(sock_key) is expected_ref:
                self._purge_sock_key_locked(sock_key)

    def _ensure_sock_identity_locked(self, sock: Any) -> int:
        sock_key = id(sock)
        cur_ref = self._sock_refs.get(sock_key)
        if cur_ref is not None:
            if isinstance(cur_ref, weakref.ReferenceType):
                if cur_ref() is sock:
                    return sock_key
                self._purge_sock_key_locked(sock_key)
            elif cur_ref is _NON_WEAKREF_SENTINEL:
                return sock_key
        try:
            new_ref: Any = weakref.ref(sock)
        except TypeError:
            self._sock_refs[sock_key] = _NON_WEAKREF_SENTINEL
            return sock_key
        self._sock_refs[sock_key] = new_ref
        _orig.orig_weakref_finalize(sock, self._on_sock_finalized, sock_key, new_ref)
        return sock_key

    def _is_closed_sock_locked(self, sock: Any) -> bool:
        if isinstance(sock, int) and not isinstance(sock, bool):
            return False
        sock_key = id(sock)
        cref = self._closed_socks.get(sock_key)
        if cref is None:
            return False
        if isinstance(cref, weakref.ReferenceType):
            if cref() is sock:
                return True
            if self._sock_refs.get(sock_key) is cref:
                self._purge_sock_key_locked(sock_key)
            else:
                self._closed_socks.pop(sock_key, None)
            return False
        return cref is _NON_WEAKREF_SENTINEL

    def _validate_existing_sock_key_locked(
        self, sock_key: int, target: Any | None = None
    ) -> bool:
        ref = self._sock_refs.get(sock_key)
        if ref is None:
            return True
        if isinstance(ref, weakref.ReferenceType):
            obj = ref()
            if obj is None:
                self._purge_sock_key_locked(sock_key)
                return False
            if target is not None and obj is not target:
                return False
        return True

    def get_or_assign_conn_id(self, sock: Any) -> int:
        """Return a deterministic 1-based connection ordinal for a socket."""
        with self._lock:
            sock_key = self._ensure_sock_identity_locked(sock)
            cid = self._conn_id_by_sock.get(sock_key)
            if cid is None:
                cid = self._next_conn_ordinal
                self._next_conn_ordinal += 1
                self._conn_id_by_sock[sock_key] = cid
            return cid

    def release_recorded_socket(self, sock: Any) -> None:
        """Drop socket->conn_id mapping on final close so recycled id(sock) values get fresh ordinals."""
        if _has_open_io_refs(sock):
            return
        sock_key = id(sock)
        with self._lock:
            cur_ref = self._sock_refs.get(sock_key)
            if cur_ref is not None and isinstance(cur_ref, weakref.ReferenceType):
                cur_obj = cur_ref()
                if cur_obj is not None and cur_obj is not sock:
                    return
            self._purge_sock_key_locked(sock_key)

    def _check_socket_open_locked(self, sock: Any) -> None:
        if self._is_closed_sock_locked(sock) or _is_socket_closed(sock):
            raise OSError(errno.EBADF, "Bad file descriptor")

    def _pin_virtual_socket_locked(
        self, sock: Any, address: Any, protocol: Any
    ) -> tuple[int, Any, Any]:
        self._check_socket_open_locked(sock)
        if not self._replay_loaded:
            raise OSError(
                errno.ENETUNREACH,
                "net_replay enabled without recorded wire frames",
            )
        _, wire_proto_cls, _, _ = _import_capsule_v2_symbols()
        norm_proto = _normalize_wire_enum(protocol, wire_proto_cls, "TCP")
        target_proto_key = _protocol_key(norm_proto)
        sock_key = self._ensure_sock_identity_locked(sock)
        self._pending_endpoints.pop(sock_key, None)

        existing = self._virtual_conns.get(sock_key)
        if existing is not None:
            mapped_conn_id, prev_addr, prev_proto = existing
            final_addr = prev_addr if address is None else address
            final_proto = prev_proto if protocol is None else norm_proto
            entry = (mapped_conn_id, final_addr, final_proto)
            self._virtual_conns[sock_key] = entry
            if protocol is not None:
                self._virtual_proto_filters[sock_key] = target_proto_key
            self._recv_buffers.setdefault(sock_key, bytearray())
            fd = _safe_socket_fileno(sock)
            if fd is not None and fd >= 0:
                self._fd_to_sock_key[fd] = sock_key
                self._sock_key_to_fd[sock_key] = fd
            return entry

        ordinal = self._conn_id_by_sock.get(sock_key)
        if ordinal is None:
            ordinal = self._next_conn_ordinal
            while ordinal in self._pinned_conn_ids:
                ordinal += 1
            self._next_conn_ordinal = ordinal + 1
            self._conn_id_by_sock[sock_key] = ordinal

        recorded_conn_ids: list[int] = []
        seen_cids: set[int] = set()
        protos_by_cid: dict[int, set[str]] = {}
        for frame in self._replay_frames:
            rcid = int(getattr(frame, "conn_id", -1))
            if rcid not in seen_cids:
                seen_cids.add(rcid)
                recorded_conn_ids.append(rcid)
            protos_by_cid.setdefault(rcid, set()).add(
                _protocol_key(getattr(frame, "protocol", None))
            )

        is_ordinal_recording = not seen_cids or all(rcid >= 1 for rcid in seen_cids)
        mapped_conn_id: int | None = None
        if is_ordinal_recording:
            mapped_conn_id = ordinal
        elif ordinal in seen_cids and ordinal not in self._pinned_conn_ids:
            mapped_conn_id = ordinal
        else:
            for rcid in recorded_conn_ids:
                if rcid in self._pinned_conn_ids:
                    continue
                if target_proto_key in protos_by_cid.get(rcid, set()):
                    mapped_conn_id = rcid
                    break
            if mapped_conn_id is None and protocol is None:
                for rcid in recorded_conn_ids:
                    if rcid not in self._pinned_conn_ids:
                        mapped_conn_id = rcid
                        break
            if mapped_conn_id is None or mapped_conn_id in self._pinned_conn_ids:
                candidate = ordinal
                while candidate in self._pinned_conn_ids or candidate in seen_cids:
                    candidate += 1
                mapped_conn_id = candidate

        self._pinned_conn_ids.add(mapped_conn_id)
        entry = (mapped_conn_id, address, norm_proto)
        self._virtual_conns[sock_key] = entry
        self._virtual_proto_filters[sock_key] = (
            target_proto_key if protocol is not None else None
        )
        self._recv_buffers.setdefault(sock_key, bytearray())
        fd = _safe_socket_fileno(sock)
        if fd is not None and fd >= 0:
            self._fd_to_sock_key[fd] = sock_key
            self._sock_key_to_fd[sock_key] = fd
        return entry

    def replay_connect(
        self, sock: Any, address: Any, protocol: Any = None
    ) -> int:
        """Bind a socket to a deterministic virtual replay connection without OS I/O."""
        with self._lock:
            mapped_conn_id, _, _ = self._pin_virtual_socket_locked(
                sock, address, protocol
            )
            return mapped_conn_id

    def register_replay_endpoint(
        self, sock: Any, address: Any = None, protocol: Any = None
    ) -> None:
        """Record an unpinned replay endpoint candidate (e.g. socketpair/accept) before first I/O or select."""
        with self._lock:
            if self._is_closed_sock_locked(sock) or _is_socket_closed(sock):
                return
            sock_key = self._ensure_sock_identity_locked(sock)
            if sock_key in self._virtual_conns:
                return
            self._pending_endpoints.setdefault(sock_key, (address, protocol))
            fd = _safe_socket_fileno(sock)
            if fd is not None and fd >= 0:
                self._fd_to_sock_key[fd] = sock_key
                self._sock_key_to_fd[sock_key] = fd

    def ensure_replay_socket(
        self, sock: Any, address: Any = None, protocol: Any = None
    ) -> bool:
        """Pin an eligible socket for virtual replay before its first readiness check."""
        with self._lock:
            if not self._replay_loaded:
                return False
            if self._is_closed_sock_locked(sock) or _is_socket_closed(sock):
                return False
            sock_key = self._ensure_sock_identity_locked(sock)
            if sock_key in self._virtual_conns:
                return True
            if sock_key in self._pending_endpoints:
                addr, proto = self._pending_endpoints.pop(sock_key)
                if address is not None and addr is None:
                    addr = address
                if protocol is not None and proto is None:
                    proto = protocol
            else:
                addr, proto = address, protocol
            self._pin_virtual_socket_locked(sock, addr, proto)
            return True

    def is_virtual_socket(self, sock: Any) -> bool:
        """Return True if sock is registered as a virtual replay socket."""
        with self._lock:
            sk = id(sock)
            if not self._validate_existing_sock_key_locked(sk, sock):
                return False
            return sk in self._virtual_conns

    def is_closed_virtual_socket(self, sock: Any) -> bool:
        """Return True if sock is tracked as a closed virtual replay socket."""
        with self._lock:
            return self._is_closed_sock_locked(sock)

    @staticmethod
    def _raise_replay_divergence(expected_str: str, actual_str: str, msg: str | None = None) -> None:
        from .scheduler import get_active_scheduler

        sched = get_active_scheduler()
        if sched is not None and not getattr(sched, "_finished", False):
            sched.report_divergence(expected=expected_str, actual=actual_str)
        raise NetReplayDivergenceError(
            msg or f"net_replay outbound payload mismatch: expected {expected_str}, got {actual_str}"
        )

    def _advance_conn_cursor_locked(self, conn_id: int) -> int:
        cursor = self._conn_replay_cursors.get(conn_id, 0)
        n = len(self._replay_frames)
        while cursor < n:
            frame = self._replay_frames[cursor]
            if int(getattr(frame, "conn_id", -1)) != conn_id:
                cursor += 1
                continue
            if cursor in self._replay_consumed:
                cursor += 1
                continue
            if not _is_inbound_direction(getattr(frame, "direction", None)):
                if cursor in self._outbound_completed or not getattr(frame, "payload_bytes", b""):
                    cursor += 1
                    continue
            break
        self._conn_replay_cursors[conn_id] = cursor
        return cursor

    def _consume_send_queue_locked(self, sock_key: int, nbytes: int) -> None:
        q = self._send_frame_queues.get(sock_key)
        if q is None:
            return
        rem = nbytes
        completed_any = False
        while q and rem > 0:
            head = q[0]
            if rem >= head[1]:
                rem -= head[1]
                q.popleft()
                self._outbound_completed.add(head[0])
                self._replay_consumed.add(head[0])
                completed_any = True
            else:
                head[1] -= rem
                rem = 0
        if completed_any:
            vc = self._virtual_conns.get(sock_key)
            if vc is not None:
                self._advance_conn_cursor_locked(vc[0])

    def replay_send(
        self,
        sock: Any,
        data: bytes,
        flags: int = 0,
        protocol: Any = None,
    ) -> int:
        """Handle outbound send on a virtual replay socket without OS I/O."""
        del flags
        payload = bytes(data)
        mismatch: tuple[str, str] | None = None
        mismatch_msg: str | None = None
        with self._lock:
            self._check_socket_open_locked(sock)
            if not self._replay_loaded:
                raise OSError(
                    errno.ENETUNREACH,
                    "net_replay enabled without recorded wire frames",
                )
            if not payload:
                return 0
            conn_id, _, conn_proto = self._pin_virtual_socket_locked(
                sock, None, protocol
            )
            if protocol is not None:
                _, wire_proto_cls, _, _ = _import_capsule_v2_symbols()
                norm_proto = _normalize_wire_enum(protocol, wire_proto_cls, "TCP")
            else:
                norm_proto = conn_proto
            target_proto_key = _protocol_key(norm_proto)
            sock_key = id(sock)
            send_buf = self._send_buffers.setdefault(sock_key, bytearray())

            has_recorded_conn = any(
                int(getattr(frame, "conn_id", -1)) == conn_id
                for frame in self._replay_frames
            )
            has_any_recorded_outbound = any(
                not _is_inbound_direction(getattr(frame, "direction", None))
                for frame in self._replay_frames
            )
            has_recorded_outbound = any(
                not _is_inbound_direction(getattr(frame, "direction", None))
                and int(getattr(frame, "conn_id", -1)) == conn_id
                and (
                    protocol is None
                    or _protocol_key(getattr(frame, "protocol", None))
                    == target_proto_key
                )
                for frame in self._replay_frames
            )

            if not send_buf:
                cursor = self._advance_conn_cursor_locked(conn_id)
                for idx in range(cursor, len(self._replay_frames)):
                    frame = self._replay_frames[idx]
                    if (
                        idx in self._outbound_loaded
                        or idx in self._outbound_completed
                        or idx in self._replay_consumed
                    ):
                        continue
                    if _is_inbound_direction(getattr(frame, "direction", None)):
                        continue
                    if int(getattr(frame, "conn_id", -1)) != conn_id:
                        continue
                    if (
                        protocol is None
                        or _protocol_key(getattr(frame, "protocol", None))
                        == target_proto_key
                    ):
                        self._outbound_loaded.add(idx)
                        frame_bytes = bytes(getattr(frame, "payload_bytes", b""))
                        if frame_bytes:
                            send_buf.extend(frame_bytes)
                            self._send_frame_queues.setdefault(
                                sock_key, collections.deque()
                            ).append([idx, len(frame_bytes)])
                            break
                        self._outbound_completed.add(idx)
                        self._replay_consumed.add(idx)
                        self._advance_conn_cursor_locked(conn_id)

            if send_buf:
                if len(payload) >= len(send_buf):
                    expected = bytes(send_buf)
                    actual_prefix = payload[: len(expected)]
                    if actual_prefix != expected:
                        self._failed_outbound_conns.add(conn_id)
                        mismatch = (repr(expected), repr(actual_prefix))
                    else:
                        send_buf.clear()
                        self._consume_send_queue_locked(sock_key, len(expected))
                        self._replay_sent.append((conn_id, norm_proto, expected))
                        return len(expected)
                else:
                    expected_prefix = bytes(send_buf[: len(payload)])
                    if payload != expected_prefix:
                        self._failed_outbound_conns.add(conn_id)
                        mismatch = (repr(expected_prefix), repr(payload))
                    else:
                        del send_buf[: len(payload)]
                        self._consume_send_queue_locked(sock_key, len(payload))
                        self._replay_sent.append((conn_id, norm_proto, payload))
                        return len(payload)
            elif has_recorded_outbound:
                self._failed_outbound_conns.add(conn_id)
                mismatch = ("<end of recorded outbound frames>", repr(payload))
            elif (
                has_recorded_conn
                and self._allow_unrecorded_outbound
                and not has_any_recorded_outbound
            ):
                self._replay_sent.append((conn_id, norm_proto, payload))
                return len(payload)
            else:
                self._failed_outbound_conns.add(conn_id)
                if not has_recorded_conn:
                    mismatch = ("<no recorded frames for connection>", repr(payload))
                    mismatch_msg = (
                        f"net_replay unrecorded outbound connection conn_id={conn_id}: "
                        f"unexpected outbound payload {payload!r}"
                    )
                else:
                    mismatch = ("<no recorded outbound frames>", repr(payload))
                    mismatch_msg = (
                        f"net_replay unexpected outbound payload on conn_id={conn_id} "
                        f"without recorded outbound frames: {payload!r}"
                    )

        expected_str, actual_str = mismatch
        self._raise_replay_divergence(expected_str, actual_str, msg=mismatch_msg)
        return 0  # unreachable

    def _find_next_replay_frame_locked(
        self,
        conn_id: int,
        target_proto_key: str,
        *,
        allow_proto_fallback: bool,
        peek_only: bool,
    ) -> tuple[int | None, bool]:
        """Locate the next unconsumed inbound frame (peek-only or consuming) for a connection."""
        cursor = self._advance_conn_cursor_locked(conn_id)
        matched_any = False
        if peek_only:
            # Preserve explicit-peek detection for consumed peeks immediately preceding cursor
            # in the current response segment (stopping at any non-peek inbound or outbound frame).
            j = cursor - 1
            while j >= 0:
                prev_frame = self._replay_frames[j]
                if int(getattr(prev_frame, "conn_id", -1)) != conn_id:
                    j -= 1
                    continue
                if not _is_inbound_direction(getattr(prev_frame, "direction", None)):
                    break
                if not _is_peek_frame(prev_frame):
                    break
                if (
                    _protocol_key(getattr(prev_frame, "protocol", None)) == target_proto_key
                    or allow_proto_fallback
                ):
                    matched_any = True
                    break
                j -= 1

        fallback_idx: int | None = None
        for idx in range(cursor, len(self._replay_frames)):
            frame = self._replay_frames[idx]
            if int(getattr(frame, "conn_id", -1)) != conn_id:
                continue
            proto_matches = (
                _protocol_key(getattr(frame, "protocol", None)) == target_proto_key
            )
            if not _is_inbound_direction(getattr(frame, "direction", None)):
                if (
                    (allow_proto_fallback or proto_matches)
                    and idx not in self._outbound_completed
                    and idx not in self._replay_consumed
                    and getattr(frame, "payload_bytes", b"")
                ):
                    # Prerequisite outbound request has not completed; do not advance past it.
                    return fallback_idx, matched_any
                continue
            if _is_peek_frame(frame) != peek_only:
                if (
                    peek_only
                    and idx not in self._replay_consumed
                    and (allow_proto_fallback or proto_matches)
                ):
                    # Do not peek past unread ordinary inbound bytes to a later explicit peek frame.
                    return fallback_idx, matched_any
                continue
            if proto_matches or allow_proto_fallback:
                matched_any = True
            if idx in self._replay_consumed:
                continue
            if proto_matches:
                return idx, matched_any
            if allow_proto_fallback and fallback_idx is None:
                fallback_idx = idx
        return fallback_idx, matched_any

    def _promote_replay_target_locked(self, target: Any) -> int | None:
        if not self._replay_loaded:
            return None
        if isinstance(target, int) and not isinstance(target, bool):
            sk = self._fd_to_sock_key.get(target)
            if sk is not None and sk in self._pending_endpoints:
                ref = self._sock_refs.get(sk)
                sock_obj = ref() if isinstance(ref, weakref.ReferenceType) else None
                if sock_obj is None or _is_socket_closed(sock_obj) or self._is_closed_sock_locked(sock_obj):
                    self._purge_sock_key_locked(sk)
                    return None
                addr, proto = self._pending_endpoints.pop(sk)
                self._pin_virtual_socket_locked(sock_obj, addr, proto)
                return sk
            return None
        sk = id(target)
        self._validate_existing_sock_key_locked(sk, target)
        if sk in self._pending_endpoints:
            if self._is_closed_sock_locked(target) or _is_socket_closed(target):
                return None
            addr, proto = self._pending_endpoints.pop(sk)
            self._pin_virtual_socket_locked(target, addr, proto)
            return sk
        fd = _safe_socket_fileno(target)
        if fd is not None and fd >= 0:
            sk2 = self._fd_to_sock_key.get(fd)
            if sk2 is not None and sk2 in self._pending_endpoints:
                ref2 = self._sock_refs.get(sk2)
                sock_obj2 = ref2() if isinstance(ref2, weakref.ReferenceType) else None
                if sock_obj2 is None or _is_socket_closed(sock_obj2) or self._is_closed_sock_locked(sock_obj2):
                    self._purge_sock_key_locked(sk2)
                    return None
                if isinstance(target, socket.socket) and sock_obj2 is not target:
                    return None
                addr, proto = self._pending_endpoints.pop(sk2)
                self._pin_virtual_socket_locked(sock_obj2, addr, proto)
                return sk2
        return None

    def _resolve_virtual_sock_key_locked(self, target: Any) -> int | None:
        if isinstance(target, int) and not isinstance(target, bool):
            sk = self._fd_to_sock_key.get(target)
            if sk is not None:
                ref = self._sock_refs.get(sk)
                if isinstance(ref, weakref.ReferenceType):
                    obj = ref()
                    if obj is None or _is_socket_closed(obj):
                        self._purge_sock_key_locked(sk)
                        return None
                if sk in self._virtual_conns:
                    return sk
            return self._promote_replay_target_locked(target)
        sk = id(target)
        if self._validate_existing_sock_key_locked(sk, target) and sk in self._virtual_conns:
            return sk
        promoted = self._promote_replay_target_locked(target)
        if promoted is not None:
            return promoted
        fd = _safe_socket_fileno(target)
        if fd is not None and fd >= 0:
            sk2 = self._fd_to_sock_key.get(fd)
            if sk2 is not None:
                ref2 = self._sock_refs.get(sk2)
                if isinstance(ref2, weakref.ReferenceType):
                    obj2 = ref2()
                    if obj2 is None or _is_socket_closed(obj2):
                        self._purge_sock_key_locked(sk2)
                        return None
                    if isinstance(target, socket.socket) and obj2 is not target:
                        return None
                if sk2 in self._virtual_conns:
                    return sk2
        return None

    def _is_virtual_readable_locked(self, sock_key: int) -> bool:
        if self._recv_buffers.get(sock_key):
            return True
        if sock_key in self._eof_socks:
            return True
        vc = self._virtual_conns.get(sock_key)
        if vc is None:
            return False
        conn_id, _, conn_proto = vc
        proto_filter = self._virtual_proto_filters.get(sock_key)
        target_proto_key = proto_filter if proto_filter is not None else _protocol_key(conn_proto)
        allow_fallback = proto_filter is None
        matched_idx, _ = self._find_next_replay_frame_locked(
            conn_id,
            target_proto_key,
            allow_proto_fallback=allow_fallback,
            peek_only=False,
        )
        if matched_idx is not None:
            return _frame_outcome(self._replay_frames[matched_idx]) in ("data", "eof")
        matched_peek_idx, _ = self._find_next_replay_frame_locked(
            conn_id,
            target_proto_key,
            allow_proto_fallback=allow_fallback,
            peek_only=True,
        )
        if matched_peek_idx is not None:
            return _frame_outcome(self._replay_frames[matched_peek_idx]) in ("data", "eof")
        return False

    def _is_virtual_writable_locked(self, sock_key: int) -> bool:
        return sock_key in self._virtual_conns and sock_key not in self._closed_socks

    def _check_select_target_open_locked(self, target: Any) -> None:
        if isinstance(target, int) and not isinstance(target, bool):
            if target < 0:
                raise ValueError("file descriptor cannot be a negative integer (-1)")
            return
        if self._is_closed_sock_locked(target):
            raise OSError(errno.EBADF, "Bad file descriptor")
        fileno_fn = getattr(target, "fileno", None)
        if callable(fileno_fn):
            fd = fileno_fn()
            if isinstance(fd, int) and fd < 0:
                raise ValueError("file descriptor cannot be a negative integer (-1)")

    def has_virtual_targets(self, *target_seqs: Any) -> bool:
        with self._lock:
            for seq in target_seqs:
                for item in seq:
                    if self._resolve_virtual_sock_key_locked(item) is not None:
                        return True
                    if not isinstance(item, int) and self._is_closed_sock_locked(item):
                        return True
        return False

    def poll_virtual_select(
        self, rlist: list[Any], wlist: list[Any], xlist: list[Any]
    ) -> tuple[list[Any], list[Any], list[Any], list[Any], list[Any], list[Any]]:
        """Partition select lists into virtual vs real items and compute virtual readiness."""
        ready_vr: list[Any] = []
        ready_vw: list[Any] = []
        real_r: list[Any] = []
        real_w: list[Any] = []
        real_x: list[Any] = []
        virt_r_ids: set[int] = set()
        virt_w_ids: set[int] = set()
        with self._lock:
            for item in rlist:
                sk = self._resolve_virtual_sock_key_locked(item)
                if sk is not None or (not isinstance(item, int) and self._is_closed_sock_locked(item)):
                    self._check_select_target_open_locked(item)
                    assert sk is not None
                    virt_r_ids.add(id(item))
                    if self._is_virtual_readable_locked(sk):
                        ready_vr.append(item)
                else:
                    real_r.append(item)
            for item in wlist:
                sk = self._resolve_virtual_sock_key_locked(item)
                if sk is not None or (not isinstance(item, int) and self._is_closed_sock_locked(item)):
                    self._check_select_target_open_locked(item)
                    assert sk is not None
                    virt_w_ids.add(id(item))
                    if self._is_virtual_writable_locked(sk):
                        ready_vw.append(item)
                else:
                    real_w.append(item)
            for item in xlist:
                sk = self._resolve_virtual_sock_key_locked(item)
                if sk is not None or (not isinstance(item, int) and self._is_closed_sock_locked(item)):
                    self._check_select_target_open_locked(item)
                else:
                    real_x.append(item)
        return ready_vr, ready_vw, real_r, real_w, real_x, [virt_r_ids, virt_w_ids]

    def selector_has_virtual_keys(self, fd_map: Any) -> bool:
        if not fd_map:
            return False
        with self._lock:
            for key in fd_map.values():
                if self._resolve_virtual_sock_key_locked(key.fileobj) is not None:
                    return True
                if self._resolve_virtual_sock_key_locked(key.fd) is not None:
                    return True
                if not isinstance(key.fileobj, int) and self._is_closed_sock_locked(key.fileobj):
                    return True
        return False

    def poll_virtual_selector_keys(
        self, keys: list[Any], *, event_read: int, event_write: int
    ) -> tuple[list[tuple[Any, int]], list[Any]]:
        """Compute virtual selector key readiness and return (virt_ready, real_keys)."""
        virt_ready: list[tuple[Any, int]] = []
        real_keys: list[Any] = []
        with self._lock:
            for key in keys:
                sk = self._resolve_virtual_sock_key_locked(key.fileobj)
                if sk is None:
                    sk = self._resolve_virtual_sock_key_locked(key.fd)
                if sk is not None or (not isinstance(key.fileobj, int) and self._is_closed_sock_locked(key.fileobj)):
                    if self._is_closed_sock_locked(key.fileobj) or key.fd < 0:
                        raise OSError(errno.EBADF, "Bad file descriptor")
                    assert sk is not None
                    ev = 0
                    if (key.events & event_read) and self._is_virtual_readable_locked(sk):
                        ev |= event_read
                    if (key.events & event_write) and self._is_virtual_writable_locked(sk):
                        ev |= event_write
                    if ev:
                        virt_ready.append((key, ev))
                else:
                    real_keys.append(key)
        return virt_ready, real_keys

    def replay_recv(
        self,
        sock: Any,
        bufsize: int,
        flags: int = 0,
        protocol: Any = None,
    ) -> bytes:
        """Read bytes from pinned virtual replay inbound frames without OS I/O."""
        req_bufsize = operator.index(bufsize)
        if req_bufsize < 0:
            raise ValueError("negative buffersize in recv")
        peek = bool(flags & getattr(socket, "MSG_PEEK", 0))
        dontwait_flag = getattr(socket, "MSG_DONTWAIT", 0)
        has_dontwait = bool(dontwait_flag and (flags & dontwait_flag))
        gettimeout_fn = getattr(sock, "gettimeout", None)
        has_timeout_attr = callable(gettimeout_fn)
        timeout_val = gettimeout_fn() if has_timeout_attr else None
        is_nonblocking = has_dontwait or (timeout_val is not None and timeout_val == 0)
        is_timed_blocking = (not has_dontwait) and (timeout_val is not None and timeout_val > 0)

        divergence_info: tuple[str, str, str | None] | None = None
        with self._lock:
            self._check_socket_open_locked(sock)
            if not self._replay_loaded:
                raise OSError(
                    errno.ENETUNREACH,
                    "net_replay enabled without recorded wire frames",
                )
            if req_bufsize == 0:
                return b""
            conn_id, _, conn_proto = self._pin_virtual_socket_locked(
                sock, None, protocol
            )
            sock_key = id(sock)
            buf = self._recv_buffers.setdefault(sock_key, bytearray())
            if protocol is not None:
                _, wire_proto_cls, _, _ = _import_capsule_v2_symbols()
                norm_proto = _normalize_wire_enum(protocol, wire_proto_cls, "TCP")
                target_proto_key = _protocol_key(norm_proto)
            else:
                target_proto_key = _protocol_key(conn_proto)

            if buf:
                chunk = bytes(buf[:req_bufsize])
                if not peek:
                    del buf[:req_bufsize]
                return chunk

            if sock_key in self._eof_socks:
                return b""

            if peek:
                matched_peek_idx, has_explicit_peeks = self._find_next_replay_frame_locked(
                    conn_id,
                    target_proto_key,
                    allow_proto_fallback=(protocol is None),
                    peek_only=True,
                )
                if matched_peek_idx is not None:
                    p_frame = self._replay_frames[matched_peek_idx]
                    p_outcome = _frame_outcome(p_frame)
                    if p_outcome == "would_block":
                        if has_timeout_attr and not is_nonblocking:
                            divergence_info = (
                                "nonblocking recv(MSG_PEEK) for recorded would_block",
                                f"blocking recv(MSG_PEEK) with timeout={timeout_val!r}",
                                f"net_replay outcome mismatch on conn_id={conn_id}: recorded would_block requires nonblocking socket",
                            )
                        else:
                            self._replay_consumed.add(matched_peek_idx)
                            self._advance_conn_cursor_locked(conn_id)
                            raise BlockingIOError(errno.EAGAIN, os.strerror(errno.EAGAIN))
                    elif p_outcome == "timeout":
                        if has_timeout_attr and not is_timed_blocking:
                            divergence_info = (
                                "timed recv(MSG_PEEK) for recorded timeout",
                                f"recv(MSG_PEEK) with timeout={timeout_val!r}",
                                f"net_replay outcome mismatch on conn_id={conn_id}: recorded timeout requires finite timeout > 0",
                            )
                        else:
                            self._replay_consumed.add(matched_peek_idx)
                            self._advance_conn_cursor_locked(conn_id)
                            raise TimeoutError("timed out")
                    elif p_outcome == "eof":
                        self._replay_consumed.add(matched_peek_idx)
                        self._advance_conn_cursor_locked(conn_id)
                        self._eof_socks.add(sock_key)
                        return b""
                    else:
                        self._replay_consumed.add(matched_peek_idx)
                        self._advance_conn_cursor_locked(conn_id)
                        peek_bytes = bytes(getattr(p_frame, "payload_bytes", b""))
                        return peek_bytes[:req_bufsize]
                elif has_explicit_peeks:
                    return b""

            if divergence_info is None:
                matched_idx, _ = self._find_next_replay_frame_locked(
                    conn_id,
                    target_proto_key,
                    allow_proto_fallback=(protocol is None),
                    peek_only=False,
                )
                if matched_idx is not None:
                    frame = self._replay_frames[matched_idx]
                    outcome = _frame_outcome(frame)
                    if outcome == "would_block":
                        if has_timeout_attr and not is_nonblocking:
                            divergence_info = (
                                "nonblocking recv() for recorded would_block",
                                f"blocking recv() with timeout={timeout_val!r}",
                                f"net_replay outcome mismatch on conn_id={conn_id}: recorded would_block requires nonblocking socket",
                            )
                        else:
                            if not peek:
                                cursor = self._conn_replay_cursors.get(conn_id, 0)
                                for j in range(cursor, matched_idx):
                                    prior = self._replay_frames[j]
                                    if (
                                        int(getattr(prior, "conn_id", -1)) == conn_id
                                        and _is_inbound_direction(getattr(prior, "direction", None))
                                        and _is_peek_frame(prior)
                                        and (
                                            protocol is None
                                            or _protocol_key(getattr(prior, "protocol", None))
                                            == target_proto_key
                                        )
                                    ):
                                        self._replay_consumed.add(j)
                                self._replay_consumed.add(matched_idx)
                                self._advance_conn_cursor_locked(conn_id)
                            raise BlockingIOError(errno.EAGAIN, os.strerror(errno.EAGAIN))
                    elif outcome == "timeout":
                        if has_timeout_attr and not is_timed_blocking:
                            divergence_info = (
                                "timed recv() for recorded timeout",
                                f"recv() with timeout={timeout_val!r}",
                                f"net_replay outcome mismatch on conn_id={conn_id}: recorded timeout requires finite timeout > 0",
                            )
                        else:
                            if not peek:
                                cursor = self._conn_replay_cursors.get(conn_id, 0)
                                for j in range(cursor, matched_idx):
                                    prior = self._replay_frames[j]
                                    if (
                                        int(getattr(prior, "conn_id", -1)) == conn_id
                                        and _is_inbound_direction(getattr(prior, "direction", None))
                                        and _is_peek_frame(prior)
                                        and (
                                            protocol is None
                                            or _protocol_key(getattr(prior, "protocol", None))
                                            == target_proto_key
                                        )
                                    ):
                                        self._replay_consumed.add(j)
                                self._replay_consumed.add(matched_idx)
                                self._advance_conn_cursor_locked(conn_id)
                            raise TimeoutError("timed out")
                    elif outcome == "eof":
                        if not peek:
                            cursor = self._conn_replay_cursors.get(conn_id, 0)
                            for j in range(cursor, matched_idx):
                                prior = self._replay_frames[j]
                                if (
                                    int(getattr(prior, "conn_id", -1)) == conn_id
                                    and _is_inbound_direction(getattr(prior, "direction", None))
                                    and _is_peek_frame(prior)
                                    and (
                                        protocol is None
                                        or _protocol_key(getattr(prior, "protocol", None))
                                        == target_proto_key
                                    )
                                ):
                                    self._replay_consumed.add(j)
                            self._replay_consumed.add(matched_idx)
                            self._advance_conn_cursor_locked(conn_id)
                            self._eof_socks.add(sock_key)
                        return b""
                    else:
                        cursor = self._conn_replay_cursors.get(conn_id, 0)
                        for j in range(cursor, matched_idx):
                            prior = self._replay_frames[j]
                            if (
                                int(getattr(prior, "conn_id", -1)) == conn_id
                                and _is_inbound_direction(getattr(prior, "direction", None))
                                and _is_peek_frame(prior)
                                and (
                                    protocol is None
                                    or _protocol_key(getattr(prior, "protocol", None))
                                    == target_proto_key
                                )
                            ):
                                self._replay_consumed.add(j)
                        self._replay_consumed.add(matched_idx)
                        self._advance_conn_cursor_locked(conn_id)
                        frame_bytes = bytes(getattr(frame, "payload_bytes", b""))
                        if frame_bytes:
                            buf.extend(frame_bytes)

            if divergence_info is None:
                if not buf:
                    if is_nonblocking:
                        raise BlockingIOError(errno.EAGAIN, os.strerror(errno.EAGAIN))
                    if has_timeout_attr:
                        conn_frames = [
                            f
                            for f in self._replay_frames
                            if int(getattr(f, "conn_id", -1)) == conn_id
                            and _is_inbound_direction(getattr(f, "direction", None))
                        ]
                        has_non_eof_outcome = any(
                            _frame_outcome(f) in ("would_block", "timeout") for f in conn_frames
                        )
                        has_eof_outcome = any(
                            _frame_outcome(f) == "eof" for f in conn_frames
                        )
                        if has_non_eof_outcome and not has_eof_outcome:
                            divergence_info = (
                                "recorded wire outcome (eof/data/would_block/timeout)",
                                "<blocking recv past non-EOF wire history>",
                                f"net_replay blocking recv on conn_id={conn_id} after non-EOF wire history ended",
                            )
                        else:
                            return b""
                    else:
                        return b""
                else:
                    chunk = bytes(buf[:req_bufsize])
                    if not peek:
                        del buf[:req_bufsize]
                    return chunk

        assert divergence_info is not None
        self._raise_replay_divergence(
            divergence_info[0], divergence_info[1], msg=divergence_info[2]
        )
        return b""  # unreachable

    def replay_recv_into(
        self,
        sock: Any,
        buffer: Any,
        nbytes: int = 0,
        flags: int = 0,
        protocol: Any = None,
    ) -> int:
        """Validate destination buffer and read replay bytes into it."""
        req_n = validate_recv_into_args(buffer, nbytes)
        data = self.replay_recv(sock, req_n, flags=flags, protocol=protocol)
        if data:
            with memoryview(buffer).cast("B") as view:
                view[: len(data)] = data
        return len(data)

    def _collect_pending_outbound_locked(
        self,
        *,
        conn_id: int | None = None,
        sock_key: int | None = None,
        proto_filter: str | None = None,
    ) -> bytes:
        pending_parts: list[bytes] = []
        if sock_key is not None:
            buf = self._send_buffers.get(sock_key)
            if buf:
                pending_parts.append(bytes(buf))
        else:
            for s_key, buf in self._send_buffers.items():
                if not buf:
                    continue
                vc = self._virtual_conns.get(s_key)
                cid = vc[0] if vc is not None else None
                if cid is not None and cid in self._failed_outbound_conns:
                    continue
                if conn_id is not None and cid != conn_id:
                    continue
                pending_parts.append(bytes(buf))

        for idx, frame in enumerate(self._replay_frames):
            if (
                idx in self._outbound_loaded
                or idx in self._outbound_completed
                or idx in self._replay_consumed
            ):
                continue
            if _is_inbound_direction(getattr(frame, "direction", None)):
                continue
            frame_cid = int(getattr(frame, "conn_id", -1))
            if frame_cid in self._failed_outbound_conns:
                continue
            if conn_id is not None and frame_cid != conn_id:
                continue
            if proto_filter is not None and _protocol_key(getattr(frame, "protocol", None)) != proto_filter:
                continue
            frame_bytes = bytes(getattr(frame, "payload_bytes", b""))
            if frame_bytes:
                pending_parts.append(frame_bytes)
        return b"".join(pending_parts)

    def validate_session_complete(self) -> None:
        """Verify all required recorded outbound bytes were sent before session completion."""
        pending = b""
        deferred: tuple[str, str, str] | None = None
        with self._lock:
            if not self._replay_loaded:
                return
            pending = self._collect_pending_outbound_locked()
            if pending:
                for frame in self._replay_frames:
                    if not _is_inbound_direction(getattr(frame, "direction", None)):
                        self._failed_outbound_conns.add(int(getattr(frame, "conn_id", -1)))
                self._deferred_outbound_mismatches.clear()
            elif self._deferred_outbound_mismatches:
                deferred = self._deferred_outbound_mismatches[0]
                self._deferred_outbound_mismatches.clear()
        if pending:
            self._raise_replay_divergence(
                repr(pending),
                "<session ended before sending required outbound bytes>",
                msg=f"net_replay missing required outbound payload at session end: {pending!r}",
            )
        if deferred is not None:
            exp_str, act_str, err_msg = deferred
            self._raise_replay_divergence(exp_str, act_str, msg=err_msg)

    def close_virtual_socket(self, sock: Any) -> None:
        """Clean up virtual replay socket state, mark closed, and validate pending outbound bytes."""
        if _has_open_io_refs(sock):
            return
        sock_key = id(sock)
        pending = b""
        unwinding = _is_unwinding_exception()
        with self._lock:
            sock_key = self._ensure_sock_identity_locked(sock)
            vc = self._virtual_conns.pop(sock_key, None)
            proto_filter = self._virtual_proto_filters.pop(sock_key, None)
            self._pending_endpoints.pop(sock_key, None)
            self._recv_buffers.pop(sock_key, None)
            send_buf = self._send_buffers.pop(sock_key, None)
            self._send_frame_queues.pop(sock_key, None)
            self._conn_id_by_sock.pop(sock_key, None)
            self._eof_socks.discard(sock_key)
            mapped_fd = self._sock_key_to_fd.pop(sock_key, None)
            if mapped_fd is not None and self._fd_to_sock_key.get(mapped_fd) == sock_key:
                self._fd_to_sock_key.pop(mapped_fd, None)
            self._closed_socks[sock_key] = self._sock_refs.get(
                sock_key, _NON_WEAKREF_SENTINEL
            )
            if vc is not None:
                conn_id = vc[0]
                if conn_id not in self._failed_outbound_conns:
                    parts: list[bytes] = []
                    if send_buf:
                        parts.append(bytes(send_buf))
                    rem_frames = self._collect_pending_outbound_locked(
                        conn_id=conn_id,
                        sock_key=-1,
                        proto_filter=proto_filter,
                    )
                    if rem_frames:
                        parts.append(rem_frames)
                    pending = b"".join(parts)
                    if pending:
                        self._failed_outbound_conns.add(conn_id)
                        if unwinding:
                            self._deferred_outbound_mismatches.append(
                                (
                                    repr(pending),
                                    "<socket closed before sending required outbound bytes>",
                                    f"net_replay socket closed with pending required outbound bytes: {pending!r}",
                                )
                            )
        if pending and not unwinding:
            self._raise_replay_divergence(
                repr(pending),
                "<socket closed before sending required outbound bytes>",
                msg=f"net_replay socket closed with pending required outbound bytes: {pending!r}",
            )

    def next_replay_payload(
        self, conn_id: int, protocol: Any = None
    ) -> bytes | None:
        """Return next unconsumed inbound payload matching conn_id+protocol, falling back to protocol/seq."""
        _, wire_proto_cls, _, _ = _import_capsule_v2_symbols()
        norm_proto = _normalize_wire_enum(protocol, wire_proto_cls, "TCP")
        target_proto_key = _protocol_key(norm_proto)
        cid = int(conn_id)

        with self._lock:
            # Pass 1: exact conn_id + protocol match on inbound non-peek frame
            for idx, frame in enumerate(self._replay_frames):
                if idx in self._replay_consumed:
                    continue
                if _is_peek_frame(frame):
                    continue
                if not _is_inbound_direction(getattr(frame, "direction", None)):
                    continue
                if (
                    int(getattr(frame, "conn_id", -1)) == cid
                    and _protocol_key(getattr(frame, "protocol", None)) == target_proto_key
                ):
                    self._replay_consumed.add(idx)
                    return bytes(getattr(frame, "payload_bytes", b""))

            # Pass 2: protocol/sequence fallback when conn_id differs during replay
            for idx, frame in enumerate(self._replay_frames):
                if idx in self._replay_consumed:
                    continue
                if _is_peek_frame(frame):
                    continue
                if not _is_inbound_direction(getattr(frame, "direction", None)):
                    continue
                if _protocol_key(getattr(frame, "protocol", None)) == target_proto_key:
                    self._replay_consumed.add(idx)
                    return bytes(getattr(frame, "payload_bytes", b""))

            return None

    def clear(self) -> None:
        with self._lock:
            self._recorded.clear()
            self._seq_by_conn.clear()
            self._replay_frames.clear()
            self._replay_consumed.clear()
            self._conn_replay_cursors.clear()
            self._replay_loaded = False
            self._sock_refs.clear()
            self._conn_id_by_sock.clear()
            self._next_conn_ordinal = 1
            self._virtual_conns.clear()
            self._pending_endpoints.clear()
            self._virtual_proto_filters.clear()
            self._pinned_conn_ids.clear()
            self._recv_buffers.clear()
            self._send_buffers.clear()
            self._send_frame_queues.clear()
            self._outbound_loaded.clear()
            self._outbound_completed.clear()
            self._failed_outbound_conns.clear()
            self._deferred_outbound_mismatches.clear()
            self._replay_sent.clear()
            self._closed_socks.clear()
            self._eof_socks.clear()
            self._fd_to_sock_key.clear()
            self._sock_key_to_fd.clear()
            self._allow_unrecorded_outbound = False


# ---------------------------------------------------------------------------
# Global Thread-Safe Runtime Config & Active Detector Accessors
# ---------------------------------------------------------------------------

_SOTA_LOCK = _orig.orig_Lock()
_SOTA_CONFIG = SotaRuntimeConfig()
_SOTA_ENABLED = False

_ACTIVE_FS_CASE = FsCaseMismatchDetector()
_ACTIVE_WAL = SqliteWalResidueDetector()
_ACTIVE_WIRE = WireFrameNetController()
_ACTIVE_FS_CHAOS = FsChaosController(seed=0)
_ACTIVE_DNS_CHAOS = DnsChaosController(seed=0)
_ACTIVE_ASYNC = AsyncEcosystemDetectors()


def get_sota_config() -> SotaRuntimeConfig:
    """Return the active SotaRuntimeConfig."""
    with _SOTA_LOCK:
        return _SOTA_CONFIG


def set_sota_config(cfg: SotaRuntimeConfig | None) -> SotaRuntimeConfig:
    """Set the active SotaRuntimeConfig and update the O(1) enabled flag."""
    global _SOTA_CONFIG, _SOTA_ENABLED, _ACTIVE_WIRE
    new_cfg = SotaRuntimeConfig() if cfg is None else cfg
    # Load and validate replay frames BEFORE publishing new_cfg globally.
    loaded_frames: list[Any] | None = None
    if new_cfg.net_replay:
        if new_cfg.net_replay_frames is not None:
            loaded_frames = load_net_replay_frames(new_cfg.net_replay_frames)
        elif new_cfg.net_replay_path is not None:
            loaded_frames = load_net_replay_frames(new_cfg.net_replay_path)
    with _SOTA_LOCK:
        prev_cfg = _SOTA_CONFIG
        prev_wire = _ACTIVE_WIRE
    if (
        prev_cfg.net_replay
        and prev_wire.has_replay_session
        and not _is_unwinding_exception()
    ):
        try:
            prev_wire.validate_session_complete()
        except BaseException:
            prev_wire.clear()
            with _SOTA_LOCK:
                _SOTA_CONFIG = new_cfg
                _SOTA_ENABLED = bool(new_cfg.any_enabled)
                if new_cfg.net_replay:
                    next_wire = WireFrameNetController()
                    if loaded_frames is not None:
                        next_wire.load_replay_frames(
                            loaded_frames,
                            allow_unrecorded_outbound=bool(
                                new_cfg.net_replay_allow_unrecorded_outbound
                            ),
                        )
                    elif new_cfg.net_replay_allow_unrecorded_outbound:
                        with next_wire._lock:
                            next_wire._allow_unrecorded_outbound = True
                    _ACTIVE_WIRE = next_wire
            raise
    if prev_cfg.net_replay:
        prev_wire.clear()
    if new_cfg.net_replay:
        if loaded_frames is None and not prev_cfg.net_replay and prev_wire.has_replay_session:
            next_wire = prev_wire
            if new_cfg.net_replay_allow_unrecorded_outbound:
                with next_wire._lock:
                    next_wire._allow_unrecorded_outbound = True
        else:
            next_wire = WireFrameNetController()
            if loaded_frames is not None:
                next_wire.load_replay_frames(
                    loaded_frames,
                    allow_unrecorded_outbound=bool(new_cfg.net_replay_allow_unrecorded_outbound),
                )
            elif new_cfg.net_replay_allow_unrecorded_outbound:
                with next_wire._lock:
                    next_wire._allow_unrecorded_outbound = True
        with _SOTA_LOCK:
            _ACTIVE_WIRE = next_wire
            _SOTA_CONFIG = new_cfg
            _SOTA_ENABLED = bool(new_cfg.any_enabled)
    else:
        with _SOTA_LOCK:
            _SOTA_CONFIG = new_cfg
            _SOTA_ENABLED = bool(new_cfg.any_enabled)
    return new_cfg


def is_sota_enabled() -> bool:
    """O(1) fast check indicating whether any SOTA detector or chaos mode is active."""
    return _SOTA_ENABLED


@contextlib.contextmanager
def sota_context(**kwargs: Any) -> Iterator[SotaRuntimeConfig]:
    """Context manager temporarily activating a SotaRuntimeConfig and restoring the prior one."""
    global _ACTIVE_FS_CHAOS, _ACTIVE_DNS_CHAOS, _ACTIVE_WIRE, _SOTA_CONFIG, _SOTA_ENABLED
    cfg = SotaRuntimeConfig(**kwargs)
    ctx_wire: WireFrameNetController | None = None
    if cfg.net_replay:
        loaded_frames: list[Any] | None = None
        if cfg.net_replay_frames is not None:
            loaded_frames = load_net_replay_frames(cfg.net_replay_frames)
        elif cfg.net_replay_path is not None:
            loaded_frames = load_net_replay_frames(cfg.net_replay_path)
        ctx_wire = WireFrameNetController()
        if loaded_frames is not None:
            ctx_wire.load_replay_frames(
                loaded_frames,
                allow_unrecorded_outbound=bool(cfg.net_replay_allow_unrecorded_outbound),
            )
        elif cfg.net_replay_allow_unrecorded_outbound:
            with ctx_wire._lock:
                ctx_wire._allow_unrecorded_outbound = True
    with _SOTA_LOCK:
        prev = _SOTA_CONFIG
        prev_wire = _ACTIVE_WIRE
        prev_fs = _ACTIVE_FS_CHAOS
        prev_dns = _ACTIVE_DNS_CHAOS
        if ctx_wire is not None:
            next_wire = ctx_wire
        elif prev.net_replay:
            next_wire = WireFrameNetController()
        else:
            next_wire = prev_wire
        _ACTIVE_WIRE = next_wire
        _SOTA_CONFIG = cfg
        _SOTA_ENABLED = bool(cfg.any_enabled)
        if "seed" in kwargs:
            _ACTIVE_FS_CHAOS = FsChaosController(seed=cfg.seed)
            _ACTIVE_DNS_CHAOS = DnsChaosController(seed=cfg.seed)
    exc_active = False
    validation_exc: BaseException | None = None
    try:
        yield cfg
    except BaseException:
        exc_active = True
        raise
    finally:
        departing_wire = get_active_wire_controller()
        if (
            cfg.net_replay
            and not exc_active
            and departing_wire.has_replay_session
            and not _is_unwinding_exception()
        ):
            try:
                departing_wire.validate_session_complete()
            except BaseException as v_exc:
                validation_exc = v_exc
        if cfg.net_replay or prev.net_replay:
            departing_wire.clear()
            if next_wire is not departing_wire:
                next_wire.clear()
        with _SOTA_LOCK:
            _ACTIVE_WIRE = prev_wire
            _SOTA_CONFIG = prev
            _SOTA_ENABLED = bool(prev.any_enabled)
            _ACTIVE_FS_CHAOS = prev_fs
            _ACTIVE_DNS_CHAOS = prev_dns
        if validation_exc is not None:
            raise validation_exc


def get_active_fs_case_detector() -> FsCaseMismatchDetector:
    with _SOTA_LOCK:
        return _ACTIVE_FS_CASE


def get_active_wal_detector() -> SqliteWalResidueDetector:
    with _SOTA_LOCK:
        return _ACTIVE_WAL


def get_active_wire_controller() -> WireFrameNetController:
    with _SOTA_LOCK:
        return _ACTIVE_WIRE


def get_active_fs_chaos() -> FsChaosController:
    with _SOTA_LOCK:
        return _ACTIVE_FS_CHAOS


def get_active_dns_chaos() -> DnsChaosController:
    with _SOTA_LOCK:
        return _ACTIVE_DNS_CHAOS


def get_active_async_detectors() -> AsyncEcosystemDetectors:
    with _SOTA_LOCK:
        return _ACTIVE_ASYNC


def reset_sota_detectors(seed: int = 0) -> None:
    """Clear all active SOTA detectors and re-seed active chaos controllers."""
    global _ACTIVE_FS_CHAOS, _ACTIVE_DNS_CHAOS
    with _SOTA_LOCK:
        fs_case = _ACTIVE_FS_CASE
        wal = _ACTIVE_WAL
        wire = _ACTIVE_WIRE
        async_det = _ACTIVE_ASYNC
        _ACTIVE_FS_CHAOS = FsChaosController(seed=seed)
        _ACTIVE_DNS_CHAOS = DnsChaosController(seed=seed)
    fs_case.clear()
    wal.clear()
    wire.clear()
    async_det.clear()
