"""PEP 669 sys.monitoring preemption and unmanaged-thread detection."""

from __future__ import annotations

import os
import sys
import sysconfig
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


class RewindMonitor:
    """Installs PEP 669 LINE or INSTRUCTION hooks with DISABLE fast-path for framework/stdlib code."""

    def __init__(
        self,
        scheduler: RewindScheduler,
        *,
        preempt_on: str = "line",
        granularity: str = "full",
        include_paths: list[str | Path] | None = None,
        project_root: str | Path | None = None,
    ) -> None:
        self.scheduler = scheduler
        self.preempt_on = preempt_on
        self.granularity = str(granularity or "full").strip().lower()
        self.project_root = os.path.abspath(os.fspath(project_root)) if project_root else None
        self.include_paths = tuple(os.path.abspath(os.fspath(p)) for p in (include_paths or ()))
        self._tool_id: int | None = None
        self._event_flag: int = 0
        self._ignored_file_cache: dict[str, bool] = {}
        self._loc_cache: dict[tuple[str, int], str] = {}
        self._instr_line_cache: dict[Any, list[tuple[int, int, int]]] = {}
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

        self._in_callback.add(ident)
        try:
            if not self.scheduler.is_managed_os_thread(ident):
                self.scheduler.report_unmanaged_thread(ident, filename, line_number, code.co_name)
                raise RewindAbortError()

            if self.scheduler.live_thread_count <= 1:
                return None

            loc = self._format_loc(filename, line_number)
            self.scheduler.yield_point(op="line", loc=loc, kind="STEP")
            return None
        finally:
            self._in_callback.discard(ident)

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

        self._in_callback.add(ident)
        try:
            line_number = self._offset_to_line(code, instruction_offset)
            if not self.scheduler.is_managed_os_thread(ident):
                self.scheduler.report_unmanaged_thread(ident, filename, line_number, code.co_name)
                raise RewindAbortError()

            if self.scheduler.live_thread_count <= 1:
                return None

            loc = self._format_loc(filename, line_number)
            self.scheduler.yield_point(op="instr", loc=loc, kind="STEP")
            return None
        finally:
            self._in_callback.discard(ident)

    def start(self) -> None:
        if self.granularity == "sync":
            return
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
        if self.preempt_on == "instruction":
            self._event_flag = m.events.INSTRUCTION
            m.register_callback(chosen_id, m.events.INSTRUCTION, self._on_instruction)
        else:
            self._event_flag = m.events.LINE
            m.register_callback(chosen_id, m.events.LINE, self._on_line)

        m.set_events(chosen_id, self._event_flag)
        m.restart_events()

    def stop(self) -> None:
        if self._tool_id is None:
            return
        m = sys.monitoring
        tid = self._tool_id
        self._tool_id = None
        try:
            m.set_events(tid, 0)
            if self._event_flag:
                m.register_callback(tid, self._event_flag, None)
            m.restart_events()
        finally:
            try:
                m.free_tool_id(tid)
            except Exception:
                pass
