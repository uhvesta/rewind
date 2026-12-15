"""Cooperative single-OS-thread stacklet virtualization with OS-thread fallback."""

from __future__ import annotations

import inspect
import os
import sys
from collections.abc import Set as AbstractSet
from dataclasses import dataclass, field
import fcntl
from typing import Any, Callable

from . import _orig

try:
    import greenlet as _greenlet_mod

    HAS_GREENLET: bool = hasattr(_greenlet_mod, "greenlet")
except ImportError:
    _greenlet_mod = None  # type: ignore[assignment]
    HAS_GREENLET = False


class StackletError(RuntimeError):
    """Raised on invalid stacklet pool state or unsafe fork-checkpoint attempts."""


@dataclass(slots=True)
class RewindStacklet:
    tid: int
    name: str
    state: str = "ready"
    backend: str = "trampoline"
    result: Any = None
    exception: BaseException | None = None
    step_count: int = 0
    _fn: Callable[..., Any] | None = None
    _args: tuple[Any, ...] = ()
    _kwargs: dict[str, Any] = field(default_factory=dict)
    _greenlet: Any = None
    _gen: Any = None
    _os_done: Any = None

    @property
    def is_alive(self) -> bool:
        return self.state != "finished"


class StackletPool:
    """Multiplexes cooperative stacklets onto a single OS thread with OS-thread fallback."""

    def __init__(self, *, force_trampoline: bool = False) -> None:
        self._force_trampoline = bool(force_trampoline)
        self._use_greenlet = bool(HAS_GREENLET and not self._force_trampoline)
        self._backend = "greenlet" if self._use_greenlet else "trampoline"
        self.stacklets: dict[int, RewindStacklet] = {}
        self._current_tid: int = 0
        self._switch_count: int = 0
        self._active_os_threads: int = 1
        self._os_thread_lock = _orig.orig_Lock()
        self._hub_greenlet: Any = None

    @property
    def backend(self) -> str:
        return self._backend

    @property
    def current_tid(self) -> int:
        return self._current_tid

    @property
    def switch_count(self) -> int:
        return self._switch_count

    @property
    def active_os_threads(self) -> int:
        return self._active_os_threads

    def spawn(
        self,
        tid: int,
        fn: Callable[..., Any],
        *args: Any,
        name: str | None = None,
        **kwargs: Any,
    ) -> RewindStacklet:
        if tid in self.stacklets:
            raise StackletError(f"Stacklet tid {tid} already exists")
        stacklet_name = name if name is not None else f"T{tid}"
        st = RewindStacklet(
            tid=tid,
            name=stacklet_name,
            state="ready",
            backend=self._backend,
            _fn=fn,
            _args=args,
            _kwargs=dict(kwargs),
        )
        self.stacklets[tid] = st
        return st

    def switch_to(self, tid: int, send_value: Any = None) -> Any:
        st = self.stacklets.get(tid)
        if st is None:
            raise StackletError(f"Unknown stacklet tid {tid}")
        if st.state in ("finished", "promoted_os"):
            raise StackletError(f"Stacklet {tid} is not runnable (state={st.state})")
        if st.state == "running":
            raise StackletError(f"Stacklet {tid} is already running")

        self._switch_count += 1
        st.step_count += 1
        prev_tid = self._current_tid
        self._current_tid = tid
        st.state = "running"

        if self._use_greenlet and st.backend == "greenlet":
            return self._switch_greenlet(st, prev_tid, send_value)
        return self._switch_trampoline(st, prev_tid, send_value)

    def _switch_greenlet(
        self,
        st: RewindStacklet,
        prev_tid: int,
        send_value: Any,
    ) -> Any:
        assert _greenlet_mod is not None
        hub = _greenlet_mod.getcurrent()
        self._hub_greenlet = hub

        if st._greenlet is None:
            def _greenlet_entry(_initial: Any = None) -> tuple[str, Any]:
                try:
                    if st._fn is None:
                        raise StackletError(f"Stacklet {st.tid} has no callable")
                    res = st._fn(*st._args, **st._kwargs)
                    st.result = res
                    st.state = "finished"
                    return ("finished", res)
                except BaseException as exc:
                    if isinstance(exc, _greenlet_mod.GreenletExit):
                        st.state = "finished"
                        return ("finished", None)
                    st.exception = exc
                    st.state = "finished"
                    return ("exception", exc)

            st._greenlet = _greenlet_mod.greenlet(_greenlet_entry, parent=hub)

        try:
            msg = st._greenlet.switch(send_value)
        finally:
            self._current_tid = prev_tid

        if isinstance(msg, tuple) and len(msg) == 2:
            tag, payload = msg
            if tag == "yield":
                if st.state != "finished":
                    st.state = "suspended"
                return payload
            if tag == "finished":
                st.state = "finished"
                return payload
            if tag == "exception":
                st.state = "finished"
                return None

        if st.state == "running":
            st.state = "finished"
        return msg

    def _switch_trampoline(
        self,
        st: RewindStacklet,
        prev_tid: int,
        send_value: Any,
    ) -> Any:
        try:
            is_first_step = st._gen is None
            if is_first_step:
                if st._fn is None:
                    raise StackletError(f"Stacklet {st.tid} has no callable")
                if inspect.isgeneratorfunction(st._fn):
                    st._gen = st._fn(*st._args, **st._kwargs)
                else:
                    ret = st._fn(*st._args, **st._kwargs)
                    if inspect.isgenerator(ret) or (
                        hasattr(ret, "__next__") and hasattr(ret, "send")
                    ):
                        st._gen = ret
                    else:
                        st.result = ret
                        st.state = "finished"
                        return ret

            if is_first_step:
                val = next(st._gen)
            else:
                val = st._gen.send(send_value)
            st.state = "suspended"
            return val
        except StopIteration as stop:
            st.result = stop.value
            st.state = "finished"
            return stop.value
        except BaseException as exc:
            st.exception = exc
            st.state = "finished"
            return None
        finally:
            self._current_tid = prev_tid

    def yield_current(self, value: Any = None) -> Any:
        cur_st = self.stacklets.get(self._current_tid)
        if (
            not self._use_greenlet
            or self._hub_greenlet is None
            or cur_st is None
            or cur_st.backend != "greenlet"
        ):
            raise StackletError(
                "yield_current() is only supported in active greenlet stacklets; "
                "trampoline stacklets must use Python `yield`"
            )
        cur_st.state = "suspended"
        return self._hub_greenlet.switch(("yield", value))

    def ready_tids(self) -> list[int]:
        return sorted(
            tid
            for tid, st in self.stacklets.items()
            if st.state in ("ready", "suspended")
        )

    def run_until_complete(
        self,
        picker: Callable[[list[int]], int] | None = None,
        *,
        on_step: Callable[[int, int], Any] | None = None,
        max_steps: int = 100_000,
        reraise: bool = False,
    ) -> dict[int, Any]:
        last_chosen: int | None = None
        step_idx = 0

        while True:
            ready = self.ready_tids()
            if not ready:
                break
            if step_idx >= max_steps:
                raise StackletError(
                    f"Exceeded max_steps={max_steps} with ready stacklets {ready}"
                )

            if picker is not None:
                chosen = int(picker(ready))
            else:
                chosen = ready[0]
                if last_chosen is not None:
                    for cand in ready:
                        if cand > last_chosen:
                            chosen = cand
                            break
                last_chosen = chosen

            if on_step is not None:
                on_step(step_idx, chosen)

            self.switch_to(chosen)
            step_idx += 1

        # Wait for any stacklets promoted to OS fallback threads
        for st in self.stacklets.values():
            if st._os_done is not None and not st._os_done.is_set():
                st._os_done.wait()

        if reraise:
            for tid in sorted(self.stacklets):
                exc = self.stacklets[tid].exception
                if exc is not None:
                    raise exc

        return {tid: st.result for tid, st in sorted(self.stacklets.items())}

    def run_blocking_c_call(
        self,
        fn: Callable[..., Any],
        *args: Any,
        **kwargs: Any,
    ) -> Any:
        done = _orig.orig_Event()
        outcome: list[Any] = [None, None]

        def _runner() -> None:
            try:
                outcome[0] = fn(*args, **kwargs)
            except BaseException as exc:
                outcome[1] = exc
            finally:
                done.set()

        with self._os_thread_lock:
            self._active_os_threads += 1
        try:
            _orig.orig_start_new_thread(_runner, ())
            done.wait()
        finally:
            with self._os_thread_lock:
                self._active_os_threads = max(1, self._active_os_threads - 1)

        if outcome[1] is not None:
            raise outcome[1]
        return outcome[0]

    def promote_to_os_thread(self, tid: int) -> RewindStacklet:
        st = self.stacklets.get(tid)
        if st is None:
            raise StackletError(f"Unknown stacklet tid {tid}")
        if st.state != "ready":
            raise StackletError(
                f"Can only promote ready stacklet {tid} (state={st.state})"
            )

        done = _orig.orig_Event()
        st._os_done = done
        st.backend = "os_thread"
        st.state = "promoted_os"

        def _os_runner() -> None:
            try:
                if st._fn is None:
                    raise StackletError(f"Stacklet {st.tid} has no callable")
                st.result = st._fn(*st._args, **st._kwargs)
            except BaseException as exc:
                st.exception = exc
            finally:
                st.state = "finished"
                with self._os_thread_lock:
                    self._active_os_threads = max(1, self._active_os_threads - 1)
                done.set()

        with self._os_thread_lock:
            self._active_os_threads += 1
        try:
            _orig.orig_start_new_thread(_os_runner, ())
        except BaseException:
            st.state = "finished"
            with self._os_thread_lock:
                self._active_os_threads = max(1, self._active_os_threads - 1)
            done.set()
            raise

        return st

    def can_fork_mid_execution(self, *, allowed_fds: AbstractSet[int] | None = None) -> bool:
        return (
            os.name == "posix"
            and hasattr(os, "fork")
            and _orig.orig_active_count() <= 1
            and len(_orig.orig_enumerate()) <= 1
            and self._active_os_threads <= 1
            and _single_os_thread()
            and (allowed_fds is None or not has_extra_open_fds(allowed_fds))
        )

    def fork_checkpoint(
        self,
        child_fn: Callable[[], int] | None = None,
    ) -> tuple[int, int] | int:
        if not self.can_fork_mid_execution():
            raise StackletError(
                "Cannot fork mid-execution with multiple active OS threads"
            )

        for stream in (sys.stdout, sys.stderr):
            if stream is not None:
                try:
                    stream.flush()
                except Exception:
                    pass

        pid = os.fork()
        if child_fn is None:
            return pid

        if pid == 0:
            rc = 1
            try:
                rc = int(child_fn() or 0)
            except BaseException:
                rc = 1
            finally:
                for stream in (sys.stdout, sys.stderr):
                    if stream is not None:
                        try:
                            stream.flush()
                        except Exception:
                            pass
                os._exit(rc)

        _, wait_status = os.waitpid(pid, 0)
        return (pid, wait_status)

    def close(self) -> None:
        for st in self.stacklets.values():
            if st._gen is not None:
                try:
                    st._gen.close()
                except BaseException:
                    pass
                st._gen = None
            st._greenlet = None
            if st.state != "finished" and st.state != "promoted_os":
                st.state = "finished"
        self.stacklets.clear()
        self._current_tid = 0
        self._switch_count = 0
        self._hub_greenlet = None


_PROC_PIDTASKINFO = 4
_PROC_TASKINFO_SIZE = 96  # sizeof(struct proc_taskinfo)
_PTI_THREADNUM_OFFSET = 84  # int32_t pti_threadnum
_libproc: Any = None


def os_thread_count() -> int | None:
    """Number of OS threads in this process as the kernel sees them, or None if unknown.

    ``threading`` only knows threads it started (or that registered via a dummy); threads started
    with ``_thread.start_new_thread`` or by native code are invisible to it, so it cannot prove a
    process is single-threaded before ``os.fork()``.
    """
    global _libproc
    if sys.platform.startswith("linux"):
        try:
            with _orig.orig_builtins_open("/proc/self/status", "rb") as fp:
                for line in fp:
                    if line.startswith(b"Threads:"):
                        return int(line.split()[1])
        except (OSError, ValueError, IndexError):
            return None
        return None
    if sys.platform == "darwin":
        try:
            import ctypes

            if _libproc is None:
                _libproc = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
            buf = ctypes.create_string_buffer(_PROC_TASKINFO_SIZE)
            got = _libproc.proc_pidinfo(
                os.getpid(), _PROC_PIDTASKINFO, ctypes.c_uint64(0), buf, _PROC_TASKINFO_SIZE
            )
            if got != _PROC_TASKINFO_SIZE:
                return None
            count = int.from_bytes(buf.raw[_PTI_THREADNUM_OFFSET:_PTI_THREADNUM_OFFSET + 4], "little")
            return count if count > 0 else None
        except Exception:
            return None
    return None


def _single_os_thread(settle_s: float = 0.05) -> bool:
    """True if the kernel reports exactly one thread, allowing a thread that just signalled completion
    (e.g. a finished blocking-call offload) a few milliseconds to leave; unknown counts are False."""
    deadline = _orig.orig_monotonic() + settle_s
    while True:
        count = os_thread_count()
        if count == 1:
            return True
        if count is None or _orig.orig_monotonic() >= deadline:
            return False
        _orig.orig_sleep(0.001)


def list_open_fds() -> set[int] | None:
    """Return open POSIX file descriptors in this process, or None if unavailable."""
    fd_dir = (
        "/proc/self/fd"
        if os.path.isdir("/proc/self/fd")
        else ("/dev/fd" if os.path.isdir("/dev/fd") else None)
    )
    if fd_dir is None:
        return None
    try:
        names = _orig.orig_listdir(fd_dir)
    except OSError:
        return None
    open_fds: set[int] = set()
    for name in names:
        try:
            fd = int(name)
        except ValueError:
            continue
        try:
            fcntl.fcntl(fd, fcntl.F_GETFD)
            open_fds.add(fd)
        except OSError:
            pass
    return open_fds


def has_extra_open_fds(allowed_fds: AbstractSet[int] | None) -> bool:
    """Return True if non-stdio open FDs exist outside ``allowed_fds`` (or if FD inspection fails)."""
    open_fds = list_open_fds()
    if open_fds is None:
        return True
    allowed = allowed_fds if allowed_fds is not None else ()
    return any(fd > 2 and fd not in allowed for fd in open_fds)


def can_fork_mid_execution(
    pool: StackletPool | None = None,
    *,
    allowed_fds: AbstractSet[int] | None = None,
) -> bool:
    """Return True only if the process provably has one OS thread, no extra user FDs, and supports fork.

    Unknown OS thread counts or unreadable FD tables count as unsafe: the caller then
    falls back to a cold run, which is slower but correct.
    """
    if pool is not None:
        return pool.can_fork_mid_execution(allowed_fds=allowed_fds)
    return (
        os.name == "posix"
        and hasattr(os, "fork")
        and _orig.orig_active_count() <= 1
        and len(_orig.orig_enumerate()) <= 1
        and _single_os_thread()
        and (allowed_fds is None or not has_extra_open_fds(allowed_fds))
    )
