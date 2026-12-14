"""Worker protocol, LEB128 schedule.bin codec, and canonical events.jsonl writer."""

from __future__ import annotations

import hashlib
import io
import json
import mmap
import os
import re
import struct
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, BinaryIO, TextIO

from . import _orig
from .capsule_v2 import _SURROGATE_RE, escape_surrogate_str, unescape_surrogate_str

STARTUP_PYTHONHASHSEED: str | None = os.environ.get("PYTHONHASHSEED")

SCHEDULE_MAGIC = b"RWND"
SCHEDULE_VERSION = 1
SCHEDULE_HEADER_FMT = "<4sHHQ"
SCHEDULE_HEADER_SIZE = struct.calcsize(SCHEDULE_HEADER_FMT)
SUPPORTED_CLI_PROTOCOL_VERSION = 1

VALID_STRATEGIES = ("pct", "pct-sync", "wakeup", "random", "conflict", "starve", "exhaustive", "guided", "surgical")
VALID_PREEMPT_ON = ("shared-op", "line", "instruction")


class HarnessConfigError(ValueError):
    """Raised when worker configuration or CLI protocol version is invalid or unsupported."""

DECISION_YIELD = 0
DECISION_CLOCK_JUMP = 1
DECISION_UNBLOCK = 2
DECISION_THREAD_EXIT = 3


def encode_uleb128(value: int) -> bytes:
    """Encode a non-negative 64-bit unsigned integer as unsigned LEB128."""
    if value < 0:
        raise ValueError(f"ULEB128 requires non-negative integer, got {value}")
    if value > 0xFFFFFFFFFFFFFFFF:
        raise ValueError(f"ULEB128 overflow (>64 bits): {value}")
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if value:
            out.append(byte | 0x80)
        else:
            out.append(byte)
            return bytes(out)


def decode_uleb128(buf: bytes | memoryview, offset: int) -> tuple[int, int]:
    """Decode unsigned LEB128 starting at offset, returning (value, next_offset)."""
    result = 0
    shift = 0
    pos = offset
    length = len(buf)
    while pos < length:
        byte = buf[pos]
        pos += 1
        if shift == 63 and byte > 0x01:
            raise ValueError("ULEB128 overflow (>64 bits)")
        result |= (byte & 0x7F) << shift
        if not (byte & 0x80):
            return result, pos
        shift += 7
    raise EOFError("Truncated ULEB128 varint")


@dataclass(slots=True)
class ScheduleHeader:
    version: int
    flags: int
    seed: int


@dataclass(slots=True)
class ScheduleDecision:
    thread_id: int
    decision_kind: int
    clock_advance_ns: int | None = None


def _raw_write_all(fd: int, data: bytes | bytearray | memoryview) -> None:
    view = memoryview(data)
    total = len(view)
    offset = 0
    while offset < total:
        written = _orig.orig_os_write(fd, view[offset:])
        if written <= 0:
            break
        offset += written


def _open_raw_fd(path: Path, flags: int) -> int:
    open_flags = flags | getattr(os, "O_BINARY", 0)
    return _orig.orig_os_open(str(path), open_flags, 0o666)


class _RawFdFile:
    """Minimal buffered raw-fd file handle immune to io.BufferedWriter/TextIOWrapper hooks
    (such as ``blockbuster`` blocking-I/O detection inside active asyncio event loops).
    """

    __slots__ = ("_fd", "_buf", "closed")

    def __init__(self, path: Path, *, append: bool = False) -> None:
        flags = os.O_WRONLY | os.O_CREAT | (os.O_APPEND if append else os.O_TRUNC)
        self._fd: int = _open_raw_fd(path, flags)
        self._buf = bytearray()
        self.closed: bool = False

    def fileno(self) -> int:
        if self.closed:
            raise ValueError("I/O operation on closed file")
        return self._fd

    def write(self, data: bytes | bytearray | memoryview | str) -> int:
        if self.closed:
            raise ValueError("I/O operation on closed file")
        raw = data.encode("utf-8") if isinstance(data, str) else data
        self._buf.extend(raw)
        if len(self._buf) >= 8192:
            _raw_write_all(self._fd, self._buf)
            self._buf.clear()
        return len(raw)

    def flush(self) -> None:
        if not self.closed and self._buf:
            _raw_write_all(self._fd, self._buf)
            self._buf.clear()

    def close(self) -> None:
        if not self.closed:
            try:
                if self._buf:
                    _raw_write_all(self._fd, self._buf)
                    self._buf.clear()
            finally:
                self.closed = True
                _orig.orig_os_close(self._fd)


def open_raw_fd_file(path: str | Path, *, append: bool = False) -> _RawFdFile:
    p = Path(path)
    with _orig.suspend_blockbuster():
        _orig.orig_os_makedirs(p.parent, exist_ok=True)
        return _RawFdFile(p, append=append)


class ScheduleWriter:
    """Streaming writer for binary schedule.bin files.

    Uses raw saved ``os.open``/``os.write``/``os.close`` instead of ``io.BufferedWriter``
    so async blocking-I/O detectors like ``blockbuster`` never trip on Rewind's own trace writes.
    """

    __slots__ = ("path", "_fp", "count")

    def __init__(self, path: str | Path, seed: int, flags: int = 0) -> None:
        self.path = Path(path)
        self._fp: Any = open_raw_fd_file(self.path, append=False)
        try:
            self._fp.write(
                struct.pack(
                    SCHEDULE_HEADER_FMT,
                    SCHEDULE_MAGIC,
                    SCHEDULE_VERSION,
                    flags,
                    seed & 0xFFFFFFFFFFFFFFFF,
                )
            )
            self._fp.flush()
        except BaseException:
            try:
                self._fp.close()
            except Exception:
                pass
            raise
        self.count = 0

    def write_decision(
        self,
        thread_id: int,
        decision_kind: int,
        clock_advance_ns: int | None = None,
    ) -> None:
        if 0 <= thread_id < 128 and decision_kind != DECISION_CLOCK_JUMP:
            self._fp.write(bytes((thread_id, decision_kind & 0xFF)))
            self.count += 1
            return
        buf = bytearray(encode_uleb128(thread_id))
        buf.append(decision_kind & 0xFF)
        if decision_kind == DECISION_CLOCK_JUMP:
            buf.extend(
                encode_uleb128(0 if clock_advance_ns is None else clock_advance_ns)
            )
        self._fp.write(buf)
        self.count += 1

    def flush(self) -> None:
        if not self._fp.closed:
            self._fp.flush()

    def close(self) -> None:
        if not self._fp.closed:
            try:
                self._fp.flush()
            finally:
                self._fp.close()


def read_schedule_bin(path: str | Path) -> tuple[ScheduleHeader, list[ScheduleDecision]]:
    """Read and validate a schedule.bin file."""
    with _orig.suspend_blockbuster():
        data = Path(path).read_bytes()
    if len(data) < SCHEDULE_HEADER_SIZE:
        raise ValueError(f"schedule.bin too short: {len(data)} bytes")
    magic, version, flags, seed = struct.unpack(SCHEDULE_HEADER_FMT, data[:SCHEDULE_HEADER_SIZE])
    if magic != SCHEDULE_MAGIC:
        raise ValueError(f"Invalid schedule.bin magic: {magic!r}")
    if version != SCHEDULE_VERSION:
        raise ValueError(f"Unsupported schedule.bin version: {version}")

    decisions: list[ScheduleDecision] = []
    pos = SCHEDULE_HEADER_SIZE
    mv = memoryview(data)
    while pos < len(data):
        tid, pos = decode_uleb128(mv, pos)
        if pos >= len(data):
            raise EOFError("Truncated schedule decision kind")
        kind = data[pos]
        pos += 1
        clock_adv: int | None = None
        if kind == DECISION_CLOCK_JUMP:
            clock_adv, pos = decode_uleb128(mv, pos)
        decisions.append(ScheduleDecision(thread_id=tid, decision_kind=kind, clock_advance_ns=clock_adv))
    return ScheduleHeader(version=version, flags=flags, seed=seed), decisions


@dataclass(slots=True)
class ParentEventsData:
    """Parsed and validated parent events.jsonl payload."""

    events: list[tuple[int, int, str, str, str, str, str, str]]
    turbo_raw: list[bytes | None]
    resolved_path: Path | None = None


def _validate_parent_event_int(raw_val: Any, field_name: str) -> int:
    """Require an actual JSON integer (rejecting bool, float, and non-numeric types)."""
    if isinstance(raw_val, bool) or not isinstance(raw_val, int):
        raise TypeError(
            f"field '{field_name}' must be an integer, not {type(raw_val).__name__}"
        )
    return raw_val


def _canonical_event_json(
    step: int,
    t: int,
    tid: str,
    kind: str,
    op: str = "",
    loc: str = "",
    res: str = "",
    detail: str = "",
) -> str:
    """Serialize one event in strict field order, escaping lone surrogates for valid UTF-8."""
    # Strict field order matching crates/rewind-core/src/events.rs
    record = {
        "step": step,
        "t": t,
        "tid": escape_surrogate_str(tid),
        "kind": escape_surrogate_str(kind),
        "op": escape_surrogate_str(op),
        "loc": escape_surrogate_str(loc),
        "res": escape_surrogate_str(res),
        "detail": escape_surrogate_str(detail),
    }
    return json.dumps(record, separators=(",", ":"), ensure_ascii=False)


def parse_reseed_event(ev_step: int, res: str, detail: str) -> tuple[int, int] | None:
    """Extract (after_step, seed) from a canonical replay.reseed event record."""
    after_step: int | None = ev_step if ev_step >= 0 else None
    reseed_val: int | None = None
    for token in f"{res} {detail}".split():
        if token.startswith("after_step="):
            try:
                after_step = int(token.split("=", 1)[1])
            except ValueError:
                pass
        elif token.startswith("seed="):
            try:
                reseed_val = int(token.split("=", 1)[1])
            except ValueError:
                pass
    if after_step is not None and after_step >= 0 and reseed_val is not None:
        return (after_step, reseed_val)
    return None


def load_parent_events(
    *,
    parent_events_path: str | Path | None = None,
    parent_schedule_path: str | Path | None = None,
    parent_events_text: str | None = None,
    collect_turbo_raw: bool = False,
    turbo_until: int = 0,
) -> ParentEventsData | None:
    """Resolve, read, and validate parent events.jsonl before opening destination writers."""
    eff_parent_events: Path | None = None
    explicit_path = parent_events_path is not None and bool(str(parent_events_path))
    if parent_events_text is None:
        with _orig.suspend_blockbuster():
            if explicit_path:
                cand = Path(parent_events_path)  # type: ignore[arg-type]
                if not cand.is_file():
                    raise HarnessConfigError(
                        f"Parent events path {cand} does not exist or is not a readable regular file"
                    )
                eff_parent_events = cand
            elif parent_schedule_path is not None:
                cand = Path(parent_schedule_path).with_name("events.jsonl")
                if cand.is_file():
                    eff_parent_events = cand
                elif cand.exists() or cand.is_symlink():
                    raise HarnessConfigError(
                        f"Parent events path {cand} is not a readable regular file"
                    )
                else:
                    return None
            else:
                return None
    elif explicit_path:
        eff_parent_events = Path(parent_events_path)  # type: ignore[arg-type]
    elif parent_schedule_path is not None:
        eff_parent_events = Path(parent_schedule_path).with_name("events.jsonl")

    parsed_parent_events: list[tuple[int, int, str, str, str, str, str, str]] = []
    parsed_parent_raw: list[bytes | None] = []
    src_label = (
        str(eff_parent_events)
        if eff_parent_events is not None
        else (str(parent_events_path) if parent_events_path is not None else "<parent events>")
    )
    json_loads = json.loads
    append_ev = parsed_parent_events.append
    append_raw = parsed_parent_raw.append
    canonical_jsonl: bool | None = None
    try:
        with _orig.suspend_blockbuster():
            with (
                io.StringIO(parent_events_text)
                if parent_events_text is not None
                else _orig.orig_builtins_open(eff_parent_events, "rb")  # type: ignore[arg-type]
            ) as fp:
                for line_no, raw_line in enumerate(fp, start=1):
                    if isinstance(raw_line, (bytes, bytearray)):
                        try:
                            line = raw_line.decode("utf-8").strip()
                        except UnicodeDecodeError as exc:
                            preview_b = bytes(raw_line[:80])
                            raise HarnessConfigError(
                                f"Invalid UTF-8 in parent events file {src_label} at line {line_no} ({preview_b!r}): {exc}"
                            ) from exc
                    else:
                        line = raw_line.strip()
                    if not line:
                        continue
                    try:
                        rec = json_loads(line)
                        if not isinstance(rec, dict):
                            raise TypeError(
                                f"expected JSON object, got {type(rec).__name__}"
                            )
                        step_val = _validate_parent_event_int(rec["step"], "step")
                        t_val = _validate_parent_event_int(rec.get("t", 0), "t")
                        ev_tuple = (
                            step_val,
                            t_val,
                            unescape_surrogate_str(str(rec.get("tid", ""))),
                            unescape_surrogate_str(str(rec.get("kind", ""))),
                            unescape_surrogate_str(str(rec.get("op", ""))),
                            unescape_surrogate_str(str(rec.get("loc", ""))),
                            unescape_surrogate_str(str(rec.get("res", ""))),
                            unescape_surrogate_str(str(rec.get("detail", ""))),
                        )
                    except Exception as exc:
                        preview = line if len(line) <= 120 else line[:117] + "..."
                        raise HarnessConfigError(
                            f"Invalid parent events file {src_label} at line {line_no} ({preview!r}): {exc}"
                        ) from exc
                    append_ev(ev_tuple)
                    if collect_turbo_raw:
                        raw_b: bytes | None = None
                        if ev_tuple[0] <= turbo_until and not ev_tuple[4].startswith("fs."):
                            canonical_line = _canonical_event_json(*ev_tuple)
                            if canonical_jsonl is None:
                                canonical_jsonl = line == canonical_line
                            if (
                                canonical_jsonl
                                and _SURROGATE_RE.search(line) is None
                                and line.startswith('{"step":')
                                and '": "' not in line
                                and '", "' not in line
                                and ("\\u" not in line or line == canonical_line)
                                and ',"detail":' in line
                            ):
                                raw_b = (line + "\n").encode("utf-8")
                        append_raw(raw_b)
    except HarnessConfigError:
        raise
    except OSError as exc:
        raise HarnessConfigError(
            f"Failed to read parent events file {src_label}: {exc}"
        ) from exc
    return ParentEventsData(
        events=parsed_parent_events,
        turbo_raw=parsed_parent_raw,
        resolved_path=eff_parent_events,
    )


def load_parent_schedule_meta(parent_schedule_path: str | Path | None) -> dict[int, int]:
    """Load and validate optional sibling schedule_meta.json reseed points."""
    if parent_schedule_path is None:
        return {}
    meta_path = Path(parent_schedule_path).with_name("schedule_meta.json")
    with _orig.suspend_blockbuster():
        if not meta_path.exists() and not meta_path.is_symlink():
            return {}
        if not meta_path.is_file():
            raise HarnessConfigError(
                f"Schedule metadata path {meta_path} is not a readable regular file"
            )
        try:
            with _orig.orig_builtins_open(meta_path, "r", encoding="utf-8") as fp:
                meta = json.load(fp)
        except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise HarnessConfigError(
                f"Invalid schedule metadata file {meta_path}: {exc}"
            ) from exc

    if not isinstance(meta, dict):
        raise HarnessConfigError(
            f"Invalid schedule metadata file {meta_path}: expected JSON object, got {type(meta).__name__}"
        )

    points: dict[int, int] = {}
    try:
        raw_step = meta.get("replayReseedAfterStep")
        raw_seed = meta.get("replayReseedSeed")
        if raw_step is not None and raw_seed is not None:
            step_val = _validate_parent_event_int(raw_step, "replayReseedAfterStep")
            if step_val < 0:
                raise ValueError("replayReseedAfterStep must be >= 0")
            points[step_val] = _validate_parent_event_int(raw_seed, "replayReseedSeed")
        raw_points = meta.get("reseedPoints")
        if raw_points is not None:
            if not isinstance(raw_points, list):
                raise TypeError(
                    f"field 'reseedPoints' must be a list, not {type(raw_points).__name__}"
                )
            for pt in raw_points:
                if not isinstance(pt, dict):
                    raise TypeError(
                        f"reseedPoints entry must be a JSON object, got {type(pt).__name__}"
                    )
                if pt.get("afterStep") is not None and pt.get("seed") is not None:
                    pt_step = _validate_parent_event_int(pt["afterStep"], "afterStep")
                    if pt_step < 0:
                        raise ValueError("afterStep must be >= 0")
                    points[pt_step] = _validate_parent_event_int(pt["seed"], "seed")
    except Exception as exc:
        raise HarnessConfigError(
            f"Invalid schedule metadata file {meta_path}: {exc}"
        ) from exc
    return points


_SPOOL_MEM_LIMIT = 262_144


class EventWriter:
    """Streaming canonical events.jsonl writer computing SHA-256 eventHash."""

    __slots__ = (
        "path",
        "defer_write",
        "_hasher",
        "count",
        "_closed",
        "_spool_mem",
        "_spool_fp",
        "_spool_path",
        "_fp",
    )

    def __init__(self, path: str | Path, *, defer_write: bool = False) -> None:
        self.path = Path(path)
        self.defer_write = bool(defer_write)
        self._hasher = hashlib.sha256()
        self.count: int = 0
        self._closed: bool = False
        self._spool_mem: io.BytesIO | None = io.BytesIO() if self.defer_write else None
        self._spool_fp: Any = None
        self._spool_path: Path | None = None
        self._fp: Any = None
        if not self.defer_write:
            self._fp = open_raw_fd_file(self.path, append=False)

    def _write_line_bytes(self, line_bytes: bytes) -> None:
        self._hasher.update(line_bytes)
        self.count += 1
        if self._closed:
            return
        if self._fp is not None and not self._fp.closed:
            self._fp.write(line_bytes)
        elif self._spool_mem is not None:
            if self._spool_mem.tell() + len(line_bytes) > _SPOOL_MEM_LIMIT:
                spool_path = self.path.with_name(f".{self.path.name}.spool")
                sp = open_raw_fd_file(spool_path, append=False)
                sp.write(self._spool_mem.getvalue())
                sp.write(line_bytes)
                self._spool_mem.close()
                self._spool_mem = None
                self._spool_fp = sp
                self._spool_path = spool_path
            else:
                self._spool_mem.write(line_bytes)
        elif self._spool_fp is not None:
            self._spool_fp.write(line_bytes)

    def emit_preformatted_line(self, line_bytes: bytes) -> None:
        """Emit an already-serialized canonical JSONL line (including trailing newline)."""
        self._write_line_bytes(line_bytes)

    def emit(
        self,
        step: int,
        t: int,
        tid: str,
        kind: str,
        op: str = "",
        loc: str = "",
        res: str = "",
        detail: str = "",
    ) -> None:
        if op.startswith("fs."):
            if res:
                res = normalize_fs_path(res)
            if detail:
                detail = normalize_fs_path(detail)
        line = _canonical_event_json(step, t, tid, kind, op, loc, res, detail) + "\n"
        self._write_line_bytes(line.encode("utf-8"))

    def materialize(self) -> None:
        """Materialize spooled events to events.jsonl on disk."""
        if self._closed or self._fp is not None:
            return
        with _orig.suspend_blockbuster():
            if self._spool_fp is not None:
                self._spool_fp.flush()
                self._spool_fp.close()
                self._spool_fp = None
                assert self._spool_path is not None
                _orig.orig_os_replace(self._spool_path, self.path)
                self._spool_path = None
                self._fp = open_raw_fd_file(self.path, append=True)
                self.defer_write = False
            elif self._spool_mem is not None:
                out_fp = open_raw_fd_file(self.path, append=False)
                try:
                    out_fp.write(self._spool_mem.getvalue())
                finally:
                    out_fp.close()
                self._spool_mem.close()
                self._spool_mem = None
                self._fp = open_raw_fd_file(self.path, append=True)
                self.defer_write = False

    def flush(self) -> None:
        if self._closed:
            return
        if self._spool_mem is not None or self._spool_fp is not None:
            self.materialize()
        if self._fp is not None and not self._fp.closed:
            self._fp.flush()

    def close(self, *, discard: bool = False) -> str:
        if not self._closed:
            with _orig.suspend_blockbuster():
                try:
                    if not discard and (self._spool_mem is not None or self._spool_fp is not None):
                        self.materialize()
                finally:
                    try:
                        if self._spool_mem is not None:
                            self._spool_mem.close()
                            self._spool_mem = None
                        if self._spool_fp is not None:
                            self._spool_fp.close()
                            self._spool_fp = None
                        if self._spool_path is not None:
                            try:
                                _orig.orig_os_unlink(self._spool_path)
                            except OSError:
                                pass
                            self._spool_path = None
                    finally:
                        try:
                            if self._fp is not None and not self._fp.closed:
                                try:
                                    self._fp.flush()
                                finally:
                                    self._fp.close()
                        finally:
                            self._closed = True
        return f"sha256:{self._hasher.hexdigest()}"

    def current_hash(self) -> str:
        return f"sha256:{self._hasher.copy().hexdigest()}"


def compute_event_hash(path: str | Path) -> str:
    """Compute canonical SHA-256 eventHash over an events.jsonl file."""
    h = hashlib.sha256()
    with _orig.suspend_blockbuster():
        with _orig.orig_builtins_open(path, "rb") as fp:
            while chunk := fp.read(65536):
                h.update(chunk)
    return f"sha256:{h.hexdigest()}"


_RE_PYTEST_OF_NUM = re.compile(r"(pytest-of-[^/]+/)pytest-\d+(?=/|$)")
_RE_PYTEST_NUM = re.compile(r"(?<=/)pytest-\d+(?=/|$)")
_RE_REWINDPY_TMP = re.compile(r"(?<=/)rewindpy-pytest-[A-Za-z0-9_-]+(?=/|$)")
_RE_TEMPFILE_ALNUM = re.compile(r"(?:(?<=[/=])|^)tmp[A-Za-z0-9]{6,}(?=/|$)")
_RE_TEMPFILE_IN_TMPDIR = re.compile(r"(/(?:tmp|T)/)tmp[A-Za-z0-9_]{6,}(?=/|$)")


def normalize_fs_path(raw: str) -> str:
    """Normalize ephemeral temp directory and Windows path separators for deterministic FS event logs."""
    if not raw:
        return raw
    s = raw.replace("\\", "/")
    s = _RE_PYTEST_OF_NUM.sub(r"\1pytest-<N>", s)
    s = _RE_PYTEST_NUM.sub("pytest-<N>", s)
    s = _RE_REWINDPY_TMP.sub("rewindpy-pytest-<TMP>", s)
    s = _RE_TEMPFILE_ALNUM.sub("tmp<TMP>", s)
    s = _RE_TEMPFILE_IN_TMPDIR.sub(r"\1tmp<TMP>", s)
    return s


def normalize_loc(filename: str | None, lineno: int | None, project_root: str | Path | None = None) -> str:
    """Normalize a source location to project-relative POSIX path:line."""
    if not filename:
        return ""
    try:
        abs_file = _orig.safe_abspath(filename)
        if project_root is not None:
            root_str = _orig.safe_abspath(os.fspath(project_root))
            try:
                rel = _orig.safe_relpath(abs_file, root_str)
            except ValueError:
                rel = abs_file
        else:
            rel = _orig.safe_relpath(abs_file)
        posix_path = rel.replace(os.sep, "/")
    except Exception:
        posix_path = filename.replace("\\", "/")
    if lineno is not None and lineno > 0:
        return f"{posix_path}:{lineno}"
    return posix_path


@dataclass(slots=True)
class WorkerConfig:
    run_id: str
    run_dir: Path
    mode: str  # "run" | "check" | "replay" | "fork"
    strategy: str  # "pct" | "pct-sync" | "wakeup" | "random" | "conflict"
    seed: int
    depth: int
    max_steps: int
    timeout_virtual_ns: int
    fork_from_step: int | None
    parent_schedule_path: Path | None
    parent_events_path: Path | None
    target: str
    target_kind: str  # "auto" | "pytest" | "script"
    preempt_on: str  # "shared-op" | "line" | "instruction"
    debug: bool
    unmanaged_block_ms: int
    project_root: Path | None = None
    detect_external_io: bool = False
    fail_on_external_io: bool = False
    fault_inject: list[str] = field(default_factory=list)
    virtual_cpus: int = 4
    timezone: str = "UTC"
    locale: str = "ROOT"
    granularity: str = "full"
    clock_chaos: bool = False
    clock_epoch_preset: str | None = None
    listdir_shuffle: bool = False
    hermetic_fs: bool = False
    fail_on_unhermetic_fs: bool = False
    gc_chaos: bool = False
    test_order_seed: int | None = None
    check_state_leak: bool = False
    detect_subprocess: bool = False
    detect_lock_cycles: bool = False
    detect_races: bool = False
    check_resource_leaks: bool = False
    cancel_chaos: bool = False
    seed_entropy: bool = False
    pct_horizon: int | None = None
    conflict_sites: list[str] = field(default_factory=list)
    spurious_wakeups: bool = False
    stale_reads: bool = False
    timeout_chaos: bool = False
    interrupt_chaos: bool = False
    collection_shuffle: bool = False
    check_static_mutation: bool = False
    detect_port_leaks: bool = False
    detect_check_then_act: bool = False
    detect_fragile_asserts: bool = False
    detect_temp_collisions: bool = False
    first_concurrent_step: int | None = None
    last_concurrent_step: int | None = None
    record_manifest: bool = True
    step_cost_ns: int | None = None
    sleep_jitter_pct: int | None = None
    fail_on_unmanaged: bool = False
    unmanaged_policy: str | None = None
    forced_step: int | None = None
    forced_tid: int | None = None
    record_branch_points: bool = False
    protocol_version: int | None = None
    pass_fast: bool = False
    turbo_prefix_until_step: int = 0
    snapshot_keypoint_step: int | None = None
    snapshot_control_pipe: str | None = None
    target_bci_set: list[str] = field(default_factory=list)
    use_stacklets: bool = False
    probe_outcome_path: Path | None = None
    probe_outcome_slot: int = 0
    sql_row_shuffle: bool = False
    detect_fs_case_mismatch: bool = False
    check_obstruction_freedom: bool = False
    tz_chaos: bool = False
    locale_chaos: bool = False
    fs_chaos: bool = False
    dns_chaos: bool = False
    net_record: bool = False
    net_replay: bool = False
    net_replay_path: Path | None = None
    net_replay_frames: list[Any] | None = None
    replay_reseed_after_step: int | None = None
    replay_reseed_seed: int | None = None
    propagate_children: bool = False


def normalize_preempt_on(raw: Any) -> str:
    """Normalize and validate the preemption granularity setting."""
    preempt_on = str(raw).strip().lower() if raw is not None else "shared-op"
    if not preempt_on:
        preempt_on = "shared-op"
    if preempt_on == "shared_op":
        preempt_on = "shared-op"
    if preempt_on not in VALID_PREEMPT_ON:
        raise ValueError(
            f"Unsupported preemptOn {preempt_on!r}; expected one of {', '.join(VALID_PREEMPT_ON)}"
        )
    return preempt_on


def _parse_optional_nonneg_int(raw: dict[str, Any], key: str) -> int | None:
    """Parse an optional non-negative integer config field, treating None/empty string as None."""
    val = raw.get(key)
    if val is None or (isinstance(val, str) and not val.strip()):
        return None
    parsed = int(val)
    if parsed < 0:
        raise ValueError(f"{key} must be >= 0")
    return parsed


def _parse_protocol_version(raw: dict[str, Any]) -> int | None:
    """Parse and validate protocolVersion from config or REWIND_CLI_PROTOCOL_VERSION."""
    raw_pv = raw.get("protocolVersion")
    if raw_pv is None:
        raw_pv = os.environ.get("REWIND_CLI_PROTOCOL_VERSION")
    if raw_pv is None or (isinstance(raw_pv, str) and not raw_pv.strip()):
        return None
    if isinstance(raw_pv, (bool, float)):
        raise HarnessConfigError(f"Invalid CLI protocol version: {raw_pv!r}")
    try:
        pv = int(raw_pv)
    except (TypeError, ValueError) as exc:
        raise HarnessConfigError(f"Invalid CLI protocol version {raw_pv!r}: {exc}") from exc
    if pv != SUPPORTED_CLI_PROTOCOL_VERSION:
        raise HarnessConfigError(
            f"Unsupported CLI protocol version {pv}; expected {SUPPORTED_CLI_PROTOCOL_VERSION}"
        )
    return pv


def read_worker_config(path: str | Path) -> WorkerConfig:
    """Load .worker_config.json produced by rewindpy CLI."""
    cfg_path = Path(path)
    try:
        with _orig.suspend_blockbuster():
            raw = json.loads(cfg_path.read_text(encoding="utf-8"))
    except OSError as exc:
        raise HarnessConfigError(f"Failed to read worker config {cfg_path}: {exc}") from exc
    except json.JSONDecodeError as exc:
        raise HarnessConfigError(f"Invalid worker config JSON in {cfg_path}: {exc}") from exc
    if not isinstance(raw, dict):
        raise HarnessConfigError(f"Worker config in {cfg_path} must be a JSON object")

    run_dir_raw = raw.get("runDir")
    if not isinstance(run_dir_raw, str) or not run_dir_raw.strip():
        raise HarnessConfigError("Worker config missing or invalid required key 'runDir'")
    run_id_raw = raw.get("runId")
    if run_id_raw is None or isinstance(run_id_raw, (bool, dict, list)) or not str(run_id_raw).strip():
        raise HarnessConfigError("Worker config missing or invalid required key 'runId'")
    target_raw = raw.get("target")
    if not isinstance(target_raw, str) or not target_raw.strip():
        raise HarnessConfigError("Worker config missing or invalid required key 'target'")

    protocol_version = _parse_protocol_version(raw)
    run_dir = Path(run_dir_raw)
    parent_sched = raw.get("parentSchedulePath")
    parent_ev = raw.get("parentEventsPath")
    proj_root = raw.get("projectRoot")
    env_unmanaged = os.environ.get("REWIND_UNMANAGED_BLOCK_MS")
    default_unmanaged = int(env_unmanaged) if env_unmanaged else 2000

    raw_fault_inject = raw.get("faultInject")
    if raw_fault_inject is None:
        fault_inject: list[str] = []
    elif isinstance(raw_fault_inject, str):
        fault_inject = [part.strip() for part in raw_fault_inject.split(",") if part.strip()]
    elif isinstance(raw_fault_inject, list):
        fault_inject = [str(part).strip() for part in raw_fault_inject if str(part).strip()]
    else:
        raise ValueError(f"faultInject must be a list of strings, got {type(raw_fault_inject).__name__}")

    raw_vcpus = raw.get("virtualCpus")
    virtual_cpus = int(raw_vcpus) if raw_vcpus is not None else 4
    if virtual_cpus <= 0:
        virtual_cpus = 4

    raw_tz = raw.get("timezone")
    timezone = str(raw_tz).strip() if raw_tz is not None else "UTC"
    if not timezone:
        timezone = "UTC"

    raw_locale = raw.get("locale")
    locale = str(raw_locale).strip() if raw_locale is not None else "ROOT"
    if not locale:
        locale = "ROOT"

    raw_gran = raw.get("granularity")
    granularity = str(raw_gran).strip().lower() if raw_gran is not None else "full"
    if not granularity:
        granularity = "full"
    if granularity not in ("full", "sync"):
        raise ValueError(f"Unsupported granularity {granularity!r}; expected 'full' or 'sync'")

    raw_epoch_preset = raw.get("clockEpochPreset")
    clock_epoch_preset = str(raw_epoch_preset).strip() if raw_epoch_preset is not None else None
    if clock_epoch_preset == "":
        clock_epoch_preset = None

    raw_test_order_seed = raw.get("testOrderSeed")
    test_order_seed = int(raw_test_order_seed) if raw_test_order_seed is not None else None

    raw_pct_horizon = raw.get("pctHorizon")
    if raw_pct_horizon is None or (isinstance(raw_pct_horizon, str) and not raw_pct_horizon.strip()):
        pct_horizon = None
    else:
        pct_horizon = int(raw_pct_horizon)
        if pct_horizon < 1:
            raise ValueError("pctHorizon must be >= 1")

    raw_conflict_sites = raw.get("conflictSites")
    if raw_conflict_sites is None:
        conflict_sites: list[str] = []
    elif isinstance(raw_conflict_sites, str):
        conflict_sites = [part.strip() for part in raw_conflict_sites.split(",") if part.strip()]
    elif isinstance(raw_conflict_sites, list):
        conflict_sites = [str(part).strip() for part in raw_conflict_sites if str(part).strip()]
    else:
        raise ValueError(
            f"conflictSites must be a list of strings, got {type(raw_conflict_sites).__name__}"
        )

    raw_strategy = raw.get("strategy")
    if raw_strategy is None:
        env_strategy = os.environ.get("REWIND_STRATEGY", "").strip().lower()
        raw_strategy = "surgical" if env_strategy == "surgical" else "pct"
    strategy = str(raw_strategy).strip().lower() if raw_strategy is not None else "pct"
    if not strategy:
        strategy = "pct"
    if strategy == "pct_sync":
        strategy = "pct-sync"
    if strategy not in VALID_STRATEGIES and strategy != "replay":
        raise ValueError(
            f"Unsupported strategy {strategy!r}; expected one of {', '.join(VALID_STRATEGIES)}"
        )

    first_concurrent_step = _parse_optional_nonneg_int(raw, "firstConcurrentStep")
    last_concurrent_step = _parse_optional_nonneg_int(raw, "lastConcurrentStep")
    raw_record_manifest = raw.get("recordManifest")
    record_manifest = True if raw_record_manifest is None else bool(raw_record_manifest)
    preempt_on = normalize_preempt_on(raw.get("preemptOn"))
    step_cost_ns = _parse_optional_nonneg_int(raw, "stepCostNs")
    sleep_jitter_pct = _parse_optional_nonneg_int(raw, "sleepJitterPct")
    fail_on_unmanaged = bool(raw.get("failOnUnmanaged", False))
    forced_step = _parse_optional_nonneg_int(raw, "forcedStep")
    forced_tid = _parse_optional_nonneg_int(raw, "forcedTid")
    record_branch_points = bool(raw.get("recordBranchPoints", False))
    mode = str(raw.get("mode", "run"))
    pass_fast = bool(raw.get("passFast", False))

    raw_turbo = raw.get("turboPrefixUntilStep")
    if raw_turbo is None:
        turbo_prefix_until_step = 0
        if mode in ("replay", "fork"):
            env_turbo = os.environ.get("REWIND_TURBO_PREFIX_UNTIL_STEP")
            if env_turbo is not None and env_turbo.strip():
                try:
                    parsed_env_turbo = int(env_turbo.strip())
                    if parsed_env_turbo >= 0:
                        turbo_prefix_until_step = parsed_env_turbo
                except ValueError:
                    pass
    else:
        if isinstance(raw_turbo, bool):
            raise ValueError("turboPrefixUntilStep must be >= 0")
        turbo_prefix_until_step = int(raw_turbo)
        if turbo_prefix_until_step < 0:
            raise ValueError("turboPrefixUntilStep must be >= 0")

    snapshot_keypoint_step = _parse_optional_nonneg_int(raw, "snapshotKeypointStep")
    if snapshot_keypoint_step is None:
        env_kp = os.environ.get("REWIND_SNAPSHOT_KEYPOINT_STEP")
        if env_kp is not None and env_kp.strip():
            snapshot_keypoint_step = int(env_kp.strip())
            if snapshot_keypoint_step < 0:
                raise ValueError("REWIND_SNAPSHOT_KEYPOINT_STEP must be >= 0")

    raw_pipe = raw.get("snapshotControlPipe")
    if raw_pipe is None:
        raw_pipe = os.environ.get("REWIND_SNAPSHOT_CONTROL_PIPE")
    snapshot_control_pipe = str(raw_pipe).strip() if raw_pipe is not None else None
    if not snapshot_control_pipe:
        snapshot_control_pipe = None

    raw_bci_set = raw.get("targetBciSet")
    if raw_bci_set is None:
        raw_bci_set = os.environ.get("REWIND_TARGET_BCI_SET")
    if raw_bci_set is None:
        target_bci_set: list[str] = []
    elif isinstance(raw_bci_set, str):
        target_bci_set = [part.strip() for part in raw_bci_set.split(",") if part.strip()]
    elif isinstance(raw_bci_set, list):
        target_bci_set = [str(part).strip() for part in raw_bci_set if str(part).strip()]
    else:
        raise ValueError(
            f"targetBciSet must be a list of strings or comma-separated string, got {type(raw_bci_set).__name__}"
        )

    raw_use_stacklets = raw.get("useStacklets")
    if raw_use_stacklets is None:
        env_stacklets = os.environ.get("REWIND_USE_STACKLETS", "").strip().lower()
        use_stacklets = env_stacklets in ("1", "true", "yes")
    elif isinstance(raw_use_stacklets, str):
        use_stacklets = raw_use_stacklets.strip().lower() in ("1", "true", "yes")
    else:
        use_stacklets = bool(raw_use_stacklets)

    raw_po_path = raw.get("probeOutcomePath")
    if raw_po_path is None:
        raw_po_path = os.environ.get("REWIND_PROBE_OUTCOME_PATH")
    probe_outcome_str = str(raw_po_path).strip() if raw_po_path is not None else ""
    probe_outcome_path = Path(probe_outcome_str) if probe_outcome_str else None

    raw_po_slot = raw.get("probeOutcomeSlot")
    if raw_po_slot is None or (isinstance(raw_po_slot, str) and not raw_po_slot.strip()):
        probe_outcome_slot = 0
    elif isinstance(raw_po_slot, bool):
        raise ValueError("probeOutcomeSlot must be >= 0")
    else:
        probe_outcome_slot = int(raw_po_slot)
        if probe_outcome_slot < 0:
            raise ValueError("probeOutcomeSlot must be >= 0")

    net_replay_path: Path | None = None
    net_replay_frames: list[Any] | None = None
    raw_net_replay = raw.get("netReplay")
    if (
        isinstance(raw_net_replay, str)
        and raw_net_replay.strip()
        and raw_net_replay.strip().lower() not in ("true", "false", "0", "1", "yes", "no")
    ):
        net_replay = True
        net_replay_path = Path(raw_net_replay.strip())
    elif isinstance(raw_net_replay, list):
        net_replay = True
        net_replay_frames = list(raw_net_replay)
    elif isinstance(raw_net_replay, str):
        net_replay = raw_net_replay.strip().lower() in ("1", "true", "yes")
    else:
        net_replay = bool(raw_net_replay)

    raw_net_replay_path = raw.get("netReplayPath")
    if not (isinstance(raw_net_replay_path, str) and raw_net_replay_path.strip()):
        raw_net_replay_path = raw.get("netReplayFile")
    has_explicit_net_replay_path = False
    if isinstance(raw_net_replay_path, str) and raw_net_replay_path.strip():
        net_replay_path = Path(raw_net_replay_path.strip())
        has_explicit_net_replay_path = True

    if net_replay_path is None and net_replay:
        env_net_replay_path = os.environ.get("REWIND_NET_REPLAY_PATH")
        if env_net_replay_path is not None and env_net_replay_path.strip():
            net_replay_path = Path(env_net_replay_path.strip())

    if raw_net_replay is None and has_explicit_net_replay_path:
        net_replay = True

    raw_net_replay_frames = raw.get("netReplayFrames")
    if isinstance(raw_net_replay_frames, list):
        net_replay_frames = list(raw_net_replay_frames)
        if raw_net_replay is None:
            net_replay = True

    replay_reseed_after_step = _parse_optional_nonneg_int(raw, "replayReseedAfterStep")
    raw_reseed_seed = raw.get("replayReseedSeed")
    if raw_reseed_seed is not None and not (
        isinstance(raw_reseed_seed, str) and not raw_reseed_seed.strip()
    ):
        replay_reseed_seed: int | None = int(raw_reseed_seed)
    else:
        replay_reseed_seed = None

    return WorkerConfig(
        run_id=str(raw["runId"]),
        run_dir=run_dir,
        mode=mode,
        strategy=strategy,
        seed=int(raw.get("seed", 0)),
        depth=int(raw.get("depth", 3)),
        max_steps=int(raw.get("maxSteps", 100_000)),
        timeout_virtual_ns=int(raw.get("timeoutVirtualNs", 30_000_000_000)),
        fork_from_step=int(raw["forkFromStep"]) if raw.get("forkFromStep") is not None else None,
        parent_schedule_path=Path(parent_sched) if parent_sched else None,
        parent_events_path=Path(parent_ev) if parent_ev else None,
        target=str(raw["target"]),
        target_kind=str(raw.get("targetKind", "auto")),
        preempt_on=preempt_on,
        debug=bool(raw.get("debug", False)),
        unmanaged_block_ms=int(raw.get("unmanagedBlockMs", default_unmanaged)),
        project_root=Path(proj_root) if proj_root else None,
        detect_external_io=bool(raw.get("detectExternalIo", False)),
        fail_on_external_io=bool(raw.get("failOnExternalIo", False)),
        fault_inject=fault_inject,
        virtual_cpus=virtual_cpus,
        timezone=timezone,
        locale=locale,
        granularity=granularity,
        clock_chaos=bool(raw.get("clockChaos", False)),
        clock_epoch_preset=clock_epoch_preset,
        listdir_shuffle=bool(raw.get("listdirShuffle", False)),
        hermetic_fs=bool(raw.get("hermeticFs", False)),
        fail_on_unhermetic_fs=bool(raw.get("failOnUnhermeticFs", False)),
        gc_chaos=bool(raw.get("gcChaos", False)),
        test_order_seed=test_order_seed,
        check_state_leak=bool(raw.get("checkStateLeak", False)),
        detect_subprocess=bool(raw.get("detectSubprocess", False)),
        detect_lock_cycles=bool(raw.get("detectLockCycles", False)),
        detect_races=bool(raw.get("detectRaces", False)),
        check_resource_leaks=bool(raw.get("checkResourceLeaks", False)),
        cancel_chaos=bool(raw.get("cancelChaos", False)),
        seed_entropy=bool(raw.get("seedEntropy", False)),
        pct_horizon=pct_horizon,
        conflict_sites=conflict_sites,
        spurious_wakeups=bool(raw.get("spuriousWakeups", False)),
        stale_reads=bool(raw.get("staleReads", False)),
        timeout_chaos=bool(raw.get("timeoutChaos", False)),
        interrupt_chaos=bool(raw.get("interruptChaos", False)),
        collection_shuffle=bool(raw.get("collectionShuffle", False)),
        check_static_mutation=bool(raw.get("checkStaticMutation", False)),
        detect_port_leaks=bool(raw.get("detectPortLeaks", False)),
        detect_check_then_act=bool(raw.get("detectCheckThenAct", False)),
        detect_fragile_asserts=bool(raw.get("detectFragileAsserts", False)),
        detect_temp_collisions=bool(raw.get("detectTempCollisions", False)),
        first_concurrent_step=first_concurrent_step,
        last_concurrent_step=last_concurrent_step,
        record_manifest=record_manifest,
        step_cost_ns=step_cost_ns,
        sleep_jitter_pct=sleep_jitter_pct,
        fail_on_unmanaged=fail_on_unmanaged,
        unmanaged_policy=(
            str(raw["unmanagedPolicy"]).strip().lower()
            if raw.get("unmanagedPolicy") is not None and str(raw.get("unmanagedPolicy")).strip()
            else None
        ),
        forced_step=forced_step,
        forced_tid=forced_tid,
        record_branch_points=record_branch_points,
        protocol_version=protocol_version,
        pass_fast=pass_fast,
        turbo_prefix_until_step=turbo_prefix_until_step,
        snapshot_keypoint_step=snapshot_keypoint_step,
        snapshot_control_pipe=snapshot_control_pipe,
        target_bci_set=target_bci_set,
        use_stacklets=use_stacklets,
        probe_outcome_path=probe_outcome_path,
        probe_outcome_slot=probe_outcome_slot,
        sql_row_shuffle=bool(raw.get("sqlRowShuffle", False)),
        detect_fs_case_mismatch=bool(raw.get("detectFsCaseMismatch", False)),
        check_obstruction_freedom=bool(raw.get("checkObstructionFreedom", False)),
        tz_chaos=bool(raw.get("tzChaos", False)),
        locale_chaos=bool(raw.get("localeChaos", False)),
        fs_chaos=bool(raw.get("fsChaos", False)),
        dns_chaos=bool(raw.get("dnsChaos", False)),
        net_record=bool(raw.get("netRecord", False)),
        net_replay=net_replay,
        net_replay_path=net_replay_path,
        net_replay_frames=net_replay_frames,
        replay_reseed_after_step=replay_reseed_after_step,
        replay_reseed_seed=replay_reseed_seed,
        propagate_children=bool(raw.get("propagateChildren", False)),
    )


@dataclass(slots=True)
class LocationInfo:
    file: str
    line: int
    function: str

    def to_dict(self) -> dict[str, Any]:
        return {"file": self.file, "line": self.line, "function": self.function}


@dataclass(slots=True)
class DeadlockEdge:
    thread: str
    holds: list[str]
    waits_for: str

    def to_dict(self) -> dict[str, Any]:
        return {"thread": self.thread, "holds": list(self.holds), "waitsFor": self.waits_for}


@dataclass(slots=True)
class DeadlockInfo:
    cycle: list[DeadlockEdge] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        return {"cycle": [e.to_dict() for e in self.cycle]}


@dataclass(slots=True)
class DivergenceInfo:
    step: int
    expected: str
    actual: str

    def to_dict(self) -> dict[str, Any]:
        return {"step": self.step, "expected": self.expected, "actual": self.actual}


def _normalize_location(loc: Any) -> dict[str, Any] | None:
    """Normalize location to None or {'file': str, 'line': int | None, 'function': str}."""
    if loc is None:
        return None
    if isinstance(loc, LocationInfo):
        return loc.to_dict()
    if isinstance(loc, dict):
        raw_file = loc.get("file", "")
        raw_line = loc.get("line")
        line_val: int | None
        if raw_line is None or isinstance(raw_line, bool):
            line_val = None
        else:
            try:
                line_val = int(raw_line)
            except (TypeError, ValueError):
                line_val = None
        raw_fn = loc.get("function", "")
        return {
            "file": "" if raw_file is None else str(raw_file),
            "line": line_val,
            "function": "" if raw_fn is None else str(raw_fn),
        }
    if isinstance(loc, str):
        s = loc.strip()
        if not s:
            return None
        head, sep, tail = s.rpartition(":")
        if sep and head and tail.isdigit():
            return {"file": head, "line": int(tail), "function": ""}
        return {"file": s, "line": None, "function": ""}
    return None


@dataclass(slots=True)
class FailureInfo:
    kind: str
    message: str
    step: int | None = None
    thread: str | None = None
    location: LocationInfo | dict[str, Any] | str | None = None
    deadlock: DeadlockInfo | None = None
    divergence: DivergenceInfo | None = None
    detail: str | None = None
    metadata: dict[str, Any] | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "kind": self.kind,
            "message": self.message,
            "step": self.step,
            "thread": self.thread,
            "location": _normalize_location(self.location),
            "deadlock": self.deadlock.to_dict() if self.deadlock is not None else None,
            "divergence": self.divergence.to_dict() if self.divergence is not None else None,
        }
        if self.detail is not None:
            out["detail"] = self.detail
        if self.metadata is not None:
            out["metadata"] = dict(self.metadata)
        return out


@dataclass(slots=True)
class WorkerResult:
    status: str  # "pass" | "fail" | "deadlock" | "timeout" | "divergence" | "unmanaged_error" | "harness_error" | "error"
    exit_code: int
    steps: int
    virtual_time_ns: int
    event_count: int
    event_hash: str
    failure: FailureInfo | None = None
    first_concurrent_step: int | None = None
    last_concurrent_step: int | None = None
    had_unmanaged: bool = False
    replayable: bool = True
    unmanaged_threads_observed: int | None = None
    unmanaged_thread_names: list[str] | None = None
    target_reached: bool | None = None
    target_name: str | None = None
    valid_completion: bool | None = None
    had_external_io: bool | None = None
    target_entry: bool | None = None
    assertion_entry: bool | None = None
    causal_boundary_reached: bool | None = None
    first_blocker: dict[str, Any] | None = None
    python_hash_seed: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "status": self.status,
            "exitCode": self.exit_code,
            "steps": self.steps,
            "virtualTimeNs": self.virtual_time_ns,
            "eventCount": self.event_count,
            "eventHash": self.event_hash,
            "failure": self.failure.to_dict() if self.failure is not None else None,
            "firstConcurrentStep": self.first_concurrent_step,
            "lastConcurrentStep": self.last_concurrent_step,
            "hadUnmanaged": self.had_unmanaged,
            "replayable": self.replayable,
        }
        if self.unmanaged_threads_observed is not None:
            out["unmanagedThreadsObserved"] = self.unmanaged_threads_observed
        if self.unmanaged_thread_names is not None:
            out["unmanagedThreadNames"] = list(self.unmanaged_thread_names)
        if self.target_reached is not None:
            out["targetReached"] = self.target_reached
        if self.target_name is not None:
            out["targetName"] = self.target_name
        if self.valid_completion is not None:
            out["validCompletion"] = self.valid_completion
        if self.had_external_io is not None:
            out["hadExternalIo"] = self.had_external_io
        if self.target_entry is not None:
            out["targetEntry"] = self.target_entry
        if self.assertion_entry is not None:
            out["assertionEntry"] = self.assertion_entry
        if self.causal_boundary_reached is not None:
            out["causalBoundaryReached"] = self.causal_boundary_reached
        if self.first_blocker is not None:
            out["firstBlocker"] = dict(self.first_blocker)
        if self.python_hash_seed is not None:
            out["pythonHashSeed"] = self.python_hash_seed
        return out


def write_worker_result(path: str | Path, result: WorkerResult) -> None:
    """Write .worker_result.json atomically."""
    out = Path(path)
    tmp = out.with_suffix(".json.tmp")
    payload = json.dumps(result.to_dict(), indent=2) + "\n"
    with _orig.suspend_blockbuster():
        _orig.orig_os_makedirs(out.parent, exist_ok=True)
        with _orig.orig_builtins_open(tmp, "w", encoding="utf-8", newline="\n") as fp:
            fp.write(payload)
        _orig.orig_os_replace(tmp, out)


PROBE_OUTCOME_MAGIC = b"RWPO0001"
PROBE_OUTCOME_SIZE = 96
PROBE_OUTCOME_FILENAME = ".probe_outcome.bin"
PROBE_OUTCOME_STRUCT = struct.Struct("<8sIiQQQQ32sQQ")

_PROBE_CODE_TO_STATUS: dict[int, str] = {
    0: "pass",
    1: "fail",
    2: "timeout",
    3: "deadlock",
    4: "divergence",
    5: "unmanaged_error",
    6: "harness_error",
    7: "error",
}
_PROBE_STATUS_TO_CODE: dict[str, int] = {v: k for k, v in _PROBE_CODE_TO_STATUS.items()}

PROBE_FLAG_TARGET_REACHED = 1 << 0
PROBE_FLAG_REPLAYABLE = 1 << 1
PROBE_FLAG_VALID_COMPLETION = 1 << 2
PROBE_FLAG_HAS_DECIDING_STEP = 1 << 3
PROBE_FLAG_PASS_FAST = 1 << 4
PROBE_FLAG_HAD_UNMANAGED = 1 << 5
PROBE_FLAG_TARGET_REACHED_KNOWN = 1 << 6
PROBE_FLAG_TARGET_REACHED_VALUE = PROBE_FLAG_TARGET_REACHED
PROBE_FLAG_HAS_JSON_FALLBACK = 1 << 7
PROBE_FLAG_HAD_EXTERNAL_IO = 1 << 8


@dataclass(slots=True)
class ProbeOutcome:
    """Fixed 96-byte binary outcome record matching crates/rewind-core/src/runner.rs (ProbeOutcomeSlot)."""

    status: str
    exit_code: int
    steps: int
    virtual_time_ns: int
    event_count: int
    flags: int
    event_hash_bytes: bytes
    deciding_step: int = -1
    seed: int = 0

    def pack(self) -> bytes:
        code = _PROBE_STATUS_TO_CODE.get(self.status)
        if code is None:
            raise ValueError(f"Unsupported ProbeOutcome status {self.status!r}")
        hash_bytes = bytes(self.event_hash_bytes)
        if len(hash_bytes) != 32:
            raise ValueError(f"event_hash_bytes must be 32 bytes, got {len(hash_bytes)}")
        flags = int(self.flags)
        if self.deciding_step >= 0:
            flags |= PROBE_FLAG_HAS_DECIDING_STEP
            raw_deciding = int(self.deciding_step) & 0xFFFFFFFFFFFFFFFF
        else:
            flags &= ~PROBE_FLAG_HAS_DECIDING_STEP
            raw_deciding = 0xFFFFFFFFFFFFFFFF
        return PROBE_OUTCOME_STRUCT.pack(
            PROBE_OUTCOME_MAGIC,
            code,
            int(self.exit_code),
            int(self.steps),
            int(self.virtual_time_ns),
            int(self.event_count),
            flags & 0xFFFFFFFFFFFFFFFF,
            hash_bytes,
            raw_deciding,
            int(self.seed) & 0xFFFFFFFFFFFFFFFF,
        )

    @classmethod
    def unpack(cls, data: bytes | bytearray | memoryview) -> ProbeOutcome:
        if len(data) < PROBE_OUTCOME_SIZE:
            raise ValueError(f"ProbeOutcome buffer too short: {len(data)} < {PROBE_OUTCOME_SIZE}")
        (
            magic,
            status_code,
            exit_code,
            steps,
            virtual_time_ns,
            event_count,
            flags,
            event_hash_bytes,
            raw_deciding,
            seed,
        ) = PROBE_OUTCOME_STRUCT.unpack_from(data, 0)
        if magic != PROBE_OUTCOME_MAGIC:
            raise ValueError(f"Invalid ProbeOutcome magic: {magic!r}")
        status = _PROBE_CODE_TO_STATUS.get(status_code)
        if status is None:
            raise ValueError(f"Invalid ProbeOutcome status code: {status_code}")
        if (flags & PROBE_FLAG_HAS_DECIDING_STEP) and raw_deciding != 0xFFFFFFFFFFFFFFFF:
            deciding_step = int(raw_deciding)
        else:
            deciding_step = -1
        return cls(
            status=status,
            exit_code=exit_code,
            steps=steps,
            virtual_time_ns=virtual_time_ns,
            event_count=event_count,
            flags=flags,
            event_hash_bytes=event_hash_bytes,
            deciding_step=deciding_step,
            seed=seed,
        )

    def event_hash_str(self) -> str:
        return "sha256:" + self.event_hash_bytes.hex()

    @classmethod
    def from_worker_result(
        cls,
        res: WorkerResult,
        *,
        deciding_step: int = -1,
        has_json_fallback: bool = True,
        seed: int = 0,
        pass_fast: bool = False,
    ) -> ProbeOutcome:
        hash_bytes = b"\x00" * 32
        raw_hash = res.event_hash or ""
        if isinstance(raw_hash, str) and raw_hash.startswith("sha256:"):
            hex_part = raw_hash[7:]
            if len(hex_part) == 64:
                try:
                    hash_bytes = bytes.fromhex(hex_part)
                except ValueError:
                    hash_bytes = b"\x00" * 32
        flags = 0
        if res.replayable:
            flags |= PROBE_FLAG_REPLAYABLE
        if res.had_unmanaged:
            flags |= PROBE_FLAG_HAD_UNMANAGED
        if res.target_reached is not None:
            flags |= PROBE_FLAG_TARGET_REACHED_KNOWN
            if res.target_reached:
                flags |= PROBE_FLAG_TARGET_REACHED
        if res.valid_completion:
            flags |= PROBE_FLAG_VALID_COMPLETION
        if pass_fast:
            flags |= PROBE_FLAG_PASS_FAST
        if has_json_fallback:
            flags |= PROBE_FLAG_HAS_JSON_FALLBACK
        if res.had_external_io:
            flags |= PROBE_FLAG_HAD_EXTERNAL_IO
        if deciding_step >= 0:
            flags |= PROBE_FLAG_HAS_DECIDING_STEP
        status = res.status if res.status in _PROBE_STATUS_TO_CODE else "error"
        return cls(
            status=status,
            exit_code=res.exit_code,
            steps=res.steps,
            virtual_time_ns=res.virtual_time_ns,
            event_count=res.event_count,
            flags=flags,
            event_hash_bytes=hash_bytes,
            deciding_step=deciding_step,
            seed=seed,
        )

    def to_worker_result(self) -> WorkerResult:
        replayable = bool(self.flags & PROBE_FLAG_REPLAYABLE)
        had_unmanaged = bool(self.flags & PROBE_FLAG_HAD_UNMANAGED)
        target_reached: bool | None = None
        if self.flags & PROBE_FLAG_TARGET_REACHED_KNOWN:
            target_reached = bool(self.flags & PROBE_FLAG_TARGET_REACHED_VALUE)
        valid_completion = bool(self.flags & PROBE_FLAG_VALID_COMPLETION)
        had_external_io = bool(self.flags & PROBE_FLAG_HAD_EXTERNAL_IO)
        return WorkerResult(
            status=self.status,
            exit_code=self.exit_code,
            steps=self.steps,
            virtual_time_ns=self.virtual_time_ns,
            event_count=self.event_count,
            event_hash=self.event_hash_str(),
            had_unmanaged=had_unmanaged,
            replayable=replayable,
            target_reached=target_reached,
            valid_completion=valid_completion,
            had_external_io=had_external_io,
        )


def write_probe_outcome(path: str | Path, outcome: ProbeOutcome, *, slot_index: int = 0) -> None:
    """Write a 96-byte ProbeOutcome record at slot_index via mmap."""
    if slot_index < 0:
        raise ValueError(f"slot_index must be >= 0, got {slot_index}")
    out = Path(path)
    payload = outcome.pack()
    offset = slot_index * PROBE_OUTCOME_SIZE
    needed_size = offset + PROBE_OUTCOME_SIZE
    with _orig.suspend_blockbuster():
        _orig.orig_os_makedirs(out.parent, exist_ok=True)
        fd = _orig.orig_os_open(str(out), os.O_RDWR | os.O_CREAT, 0o644)
        try:
            cur_size = _orig.orig_os_fstat(fd).st_size
            if cur_size < needed_size:
                os.ftruncate(fd, needed_size)
            with mmap.mmap(fd, needed_size, access=mmap.ACCESS_WRITE) as mm:
                mm[offset:needed_size] = payload
                mm.flush()
        finally:
            _orig.orig_os_close(fd)


def invalidate_probe_outcome(path: str | Path, *, slot_index: int = 0) -> None:
    """Zero the 96-byte slot so it decodes as "no result" until a new attempt publishes one.

    A zero slot has no ``RWPO0001`` magic: ``read_probe_outcome`` raises and the Rust reader
    (``ProbeOutcome::read_from_slot``) errors and falls back to ``.worker_result.json``.
    A missing file or a file that does not reach the slot already holds no result for it.
    """
    if slot_index < 0:
        raise ValueError(f"slot_index must be >= 0, got {slot_index}")
    offset = slot_index * PROBE_OUTCOME_SIZE
    with _orig.suspend_blockbuster():
        try:
            fd = _orig.orig_os_open(os.fspath(path), os.O_RDWR)
        except FileNotFoundError:
            return
        try:
            if _orig.orig_os_fstat(fd).st_size < offset + PROBE_OUTCOME_SIZE:
                return
            os.lseek(fd, offset, os.SEEK_SET)
            view = memoryview(bytes(PROBE_OUTCOME_SIZE))
            while view:
                view = view[_orig.orig_os_write(fd, view):]
        finally:
            _orig.orig_os_close(fd)


def read_probe_outcome(path: str | Path, *, slot_index: int = 0) -> ProbeOutcome:
    """Read and unpack a 96-byte ProbeOutcome record at slot_index via mmap."""
    if slot_index < 0:
        raise ValueError(f"slot_index must be >= 0, got {slot_index}")
    offset = slot_index * PROBE_OUTCOME_SIZE
    needed_size = offset + PROBE_OUTCOME_SIZE
    with _orig.suspend_blockbuster():
        fd = _orig.orig_os_open(os.fspath(path), os.O_RDONLY)
        try:
            cur_size = _orig.orig_os_fstat(fd).st_size
            if cur_size < needed_size:
                raise ValueError(f"ProbeOutcome file {path} too small ({cur_size} < {needed_size})")
            with mmap.mmap(fd, needed_size, access=mmap.ACCESS_READ) as mm:
                return ProbeOutcome.unpack(mm[offset:needed_size])
        finally:
            _orig.orig_os_close(fd)
