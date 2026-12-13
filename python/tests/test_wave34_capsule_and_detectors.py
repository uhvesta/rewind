"""Wave 34 tests for capsule-v2 binary codec, always-on pytest hooks/installer, and SOTA detectors."""

from __future__ import annotations

import asyncio
import hashlib
import os
import socket
import sqlite3
import struct
import sys
import types
import unittest.mock as mock
import uuid
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from rewindpy import _orig, capsule_v2, patch, pytest_plugin
from rewindpy.capsule_v2 import (
    CAPSULE_V2_MAGIC,
    CAPSULE_V2_VERSION,
    FOOTER_LEN,
    HEADER_LEN,
    SLAB_COUNT,
    CapsuleV2,
    CapsuleV2Recorder,
    ClockRngEntry,
    ClockRngKind,
    EntropyHeader,
    EnvFileTable,
    FailureAnchor,
    SampledThread,
    SyncOpKind,
    SyncRingEntry,
    WireDirection,
    WireFrame,
    WireProtocol,
    get_active_capsule_recorder,
    set_active_capsule_recorder,
)
from rewindpy.detectors_sota import (
    AnyioClockBridge,
    AsyncEcosystemDetectors,
    AsyncSessionConcurrencyGuard,
    BackgroundTasksTeardownDetector,
    DnsChaosController,
    FixtureAndMockResidueTracker,
    FreeThreadedConflictAmplifier,
    FsCaseMismatchDetector,
    FsChaosController,
    LocaleChaosController,
    RedisPubSubRaceDetector,
    SotaRuntimeConfig,
    SqliteWalResidueDetector,
    SqlRowShuffler,
    TimezoneChaosController,
    TrioClockBridge,
    UvloopClockBridge,
    WireFrameNetController,
    deterministic_uuid7,
    get_active_fs_case_detector,
    get_active_wal_detector,
    get_active_wire_controller,
    get_sota_config,
    is_free_threaded_python,
    is_sota_enabled,
    reset_sota_detectors,
    seed_ml_libraries,
    set_sota_config,
    sota_context,
    sql_select_lacks_top_level_order_by,
)
from rewindpy.install_pytest import (
    MARKER_END,
    MARKER_START,
    install_pytest_always_on,
    pytest_always_on_status,
    uninstall_pytest_always_on,
)

try:
    import tomllib as _tomllib
except ImportError:  # Python < 3.11
    _tomllib = None  # type: ignore[assignment]


@pytest.fixture(autouse=True)
def _restore_runtime_state():
    was_patched = patch._PATCHED
    prev_recorder = get_active_capsule_recorder()
    prev_sota = get_sota_config()
    patch.uninstall_patches()
    reset_sota_detectors()
    set_sota_config(None)
    set_active_capsule_recorder(None)
    try:
        yield
    finally:
        patch.uninstall_patches()
        reset_sota_detectors()
        set_sota_config(prev_sota)
        set_active_capsule_recorder(prev_recorder)
        if was_patched:
            patch.install_patches()


def _parse_slabs(raw: bytes) -> dict[int, memoryview]:
    mv = memoryview(raw)
    body = mv[HEADER_LEN:-FOOTER_LEN]
    pos = 0
    slabs: dict[int, memoryview] = {}
    for _ in range(SLAB_COUNT):
        tag = body[pos]
        length = struct.unpack_from("<I", body, pos + 1)[0]
        pos += 5
        slabs[tag] = body[pos : pos + length]
        pos += length
    assert pos == len(body)
    return slabs


# ---------------------------------------------------------------------------
# 1. Capsule-v2 Binary Codec & Byte-Exactness
# ---------------------------------------------------------------------------


def test_capsule_v2_roundtrip_and_byte_exact_layout(tmp_path: Path) -> None:
    sync_entries = [
        SyncRingEntry(thread_id=1, lamport_clock=1, op_kind=SyncOpKind.LOCK, resource_id=101, site_id=11),
        SyncRingEntry(thread_id=2, lamport_clock=2, op_kind=SyncOpKind.UNLOCK, resource_id=101, site_id=12),
        SyncRingEntry(thread_id=2, lamport_clock=3, op_kind=SyncOpKind.PARK, resource_id=202, site_id=13),
        SyncRingEntry(thread_id=1, lamport_clock=4, op_kind=SyncOpKind.UNPARK, resource_id=202, site_id=14),
        SyncRingEntry(thread_id=3, lamport_clock=5, op_kind=SyncOpKind.TASK_SUBMIT, resource_id=303, site_id=15),
        SyncRingEntry(thread_id=4, lamport_clock=6, op_kind=SyncOpKind.AWAIT, resource_id=404, site_id=16),
    ]
    entropy = EntropyHeader(
        master_entropy_seed=0x1234_5678_9ABC_DEF0,
        salt32l=-987_654_321_012_345,
        python_hash_seed=0xDEAD_BEEF,
        virtual_clock_epoch_ns=1_700_000_000_123_456_789,
        timezone="America/New_York",
        locale="en_US.UTF-8",
    )
    clocks = [
        ClockRngEntry(
            seq=1,
            thread_id=1,
            kind=ClockRngKind.SYSTEM_CLOCK,
            site_id=21,
            value_u64=1_700_000_000_000,
            value_i64=-42,
        ),
        ClockRngEntry(
            seq=2,
            thread_id=2,
            kind=ClockRngKind.UNSEEDED_RNG,
            site_id=22,
            value_u64=0xFEED_FACE_CAFE_BABE,
            value_i64=-9_000_000_000_000,
        ),
    ]
    wires = [
        WireFrame(
            conn_id=7,
            protocol=WireProtocol.TCP,
            direction=WireDirection.OUTBOUND,
            seq=1,
            payload_bytes=b"PING\r\n",
        ),
        WireFrame(
            conn_id=7,
            protocol=WireProtocol.HTTP,
            direction=WireDirection.INBOUND,
            seq=2,
            payload_bytes=b"HTTP/1.1 200 OK\r\n\r\n",
        ),
    ]
    env_table = EnvFileTable(
        env_vars={"Z_KEY": "zval", "A_KEY": "aval", "M_KEY": "mval"},
        sys_props={"z.prop": "2", "a.prop": "1"},
        workspace_files_read=["b.py", "a.py"],
        worker_prefix_tests=["tests/test_a.py::test_1", "tests/test_a.py::test_2"],
    )
    anchor = FailureAnchor(
        target_id="tests/test_flaky.py::test_race",
        exception_class="AssertionError",
        message="expected 2, got 1",
        stack_frames=["tests/test_flaky.py:42:test_race", "src/mod.py:10:work"],
        frozen_before_teardown=True,
        sampled_threads=[
            SampledThread(
                thread_id=1,
                name="MainThread",
                state="RUNNABLE",
                stack_frames=["tests/test_flaky.py:42:test_race"],
            ),
            SampledThread(
                thread_id=2,
                name="Worker-1",
                state="WAITING",
                stack_frames=["src/mod.py:19:wait"],
            ),
        ],
    )
    cap = CapsuleV2(
        sync_ring=sync_entries,
        entropy_header=entropy,
        clock_rng_entries=clocks,
        wire_frames=wires,
        env_file_table=env_table,
        failure_anchor=anchor,
    )

    raw = cap.encode_binary()
    assert raw[:8] == CAPSULE_V2_MAGIC == b"RWCAP002"
    version, slab_count = struct.unpack_from("<II", raw, 8)
    assert version == CAPSULE_V2_VERSION == 2
    assert slab_count == SLAB_COUNT == 5
    assert len(raw[-FOOTER_LEN:]) == 32
    assert raw[-FOOTER_LEN:] == hashlib.sha256(raw[:-FOOTER_LEN]).digest()

    slabs = _parse_slabs(raw)
    assert set(slabs.keys()) == {1, 2, 3, 4, 5}
    # Slab 1: u32 count + 29 bytes per SyncRingEntry
    assert capsule_v2._SYNC_ENTRY_STRUCT.size == 29
    assert len(slabs[1]) == 4 + 29 * len(sync_entries)
    assert struct.unpack_from("<I", slabs[1], 0)[0] == len(sync_entries)

    # Slab 2: tail holds u32 count + 37 bytes per ClockRngEntry
    assert capsule_v2._CLOCK_RNG_ENTRY_STRUCT.size == 37
    clock_tail_len = 4 + 37 * len(clocks)
    clock_count = struct.unpack_from("<I", slabs[2], len(slabs[2]) - clock_tail_len)[0]
    assert clock_count == len(clocks)

    # Slab 4: env_vars encoded in sorted UTF-8 key order (A_KEY before M_KEY before Z_KEY)
    slab4_bytes = bytes(slabs[4])
    idx_a = slab4_bytes.index(b"A_KEY")
    idx_m = slab4_bytes.index(b"M_KEY")
    idx_z = slab4_bytes.index(b"Z_KEY")
    assert idx_a < idx_m < idx_z

    decoded = CapsuleV2.decode_binary(raw)
    assert decoded == cap
    assert list(decoded.env_file_table.env_vars.keys()) == ["A_KEY", "M_KEY", "Z_KEY"]
    assert list(decoded.env_file_table.sys_props.keys()) == ["a.prop", "z.prop"]
    assert decoded.entropy_header.salt32l == -987_654_321_012_345
    assert decoded.entropy_header.python_hash_seed == 0xDEAD_BEEF
    assert decoded.failure_anchor.frozen_before_teardown is True

    out_file = tmp_path / "nested" / "capsule-v2.bin"
    cap.write_binary_file(out_file)
    assert CapsuleV2.read_binary_file(out_file) == cap
    assert cap.content_sha256() == raw[-FOOTER_LEN:].hex()
    assert cap.failure_signature() == "AssertionError:expected 2, got 1:tests/test_flaky.py:42:test_race"


def test_capsule_v2_tamper_and_header_rejection() -> None:
    cap = CapsuleV2(
        sync_ring=[SyncRingEntry(thread_id=1, lamport_clock=1, op_kind=SyncOpKind.LOCK)],
        failure_anchor=FailureAnchor(target_id="t", exception_class="RuntimeError", message="boom"),
    )
    raw = bytearray(cap.encode_binary())

    # Flip 1 byte inside body -> SHA-256 mismatch
    tampered_body = bytearray(raw)
    tampered_body[HEADER_LEN + 10] ^= 0x01
    with pytest.raises(ValueError, match="SHA-256"):
        CapsuleV2.decode_binary(bytes(tampered_body))

    # Flip 1 byte in footer -> SHA-256 mismatch
    tampered_footer = bytearray(raw)
    tampered_footer[-1] ^= 0x80
    with pytest.raises(ValueError, match="SHA-256"):
        CapsuleV2.decode_binary(bytes(tampered_footer))

    # Bad magic
    bad_magic = b"RWCAP001" + bytes(raw[8:])
    with pytest.raises(ValueError, match="magic"):
        CapsuleV2.decode_binary(bad_magic)

    # Bad version
    bad_ver = bytearray(raw)
    struct.pack_into("<I", bad_ver, 8, 99)
    with pytest.raises(ValueError, match="version"):
        CapsuleV2.decode_binary(bytes(bad_ver))


# ---------------------------------------------------------------------------
# 2. CapsuleV2Recorder Failure-Only Semantics & Zero Phantom Locks
# ---------------------------------------------------------------------------


def test_capsule_v2_recorder_uses_orig_lock_and_failure_only_lifecycle(tmp_path: Path) -> None:
    # Even with Rewind patches active, CapsuleV2Recorder must hold an original OS lock.
    patch.install_patches()
    cap_path = tmp_path / "caps" / "capsule-v2.bin"
    recorder = CapsuleV2Recorder(output_path=cap_path, master_entropy_seed=1234)
    assert type(recorder._lock) is type(_orig.orig_Lock())
    assert not isinstance(recorder._lock, patch.RewindLock)
    patch.uninstall_patches()

    # Pass path: 0 disk writes and records worker_prefix_tests
    recorder.begin_test("test_mod.py::test_pass_1")
    recorder.record_sync(SyncOpKind.LOCK, resource_id=1, site_id=10)
    recorder.record_file_read("src/a.py")
    assert recorder.reset_on_pass(target_id="test_mod.py::test_pass_1") is False
    assert not cap_path.exists()
    assert recorder.worker_prefix_tests == ["test_mod.py::test_pass_1"]

    # Stale capsule deletion on pass
    cap_path.parent.mkdir(parents=True, exist_ok=True)
    cap_path.write_bytes(b"stale-bytes")
    recorder.begin_test("test_mod.py::test_pass_2")
    assert recorder.reset_on_pass(target_id="test_mod.py::test_pass_2") is True
    assert not cap_path.exists()
    assert recorder.worker_prefix_tests == [
        "test_mod.py::test_pass_1",
        "test_mod.py::test_pass_2",
    ]

    # Failure path: freeze BEFORE teardown, ignore post-freeze mutations, flush valid binary
    recorder.begin_test("test_mod.py::test_fail")
    recorder.record_sync(SyncOpKind.LOCK, resource_id=55, site_id=77)
    recorder.record_clock_rng(ClockRngKind.NANO_TIME, value_u64=999, value_i64=999)
    recorder.record_wire_frame(1, WireProtocol.TCP, WireDirection.INBOUND, b"hello")
    recorder.record_env_var("MODE", "ci")
    recorder.record_file_read("data/b.txt")
    recorder.record_file_read("data/a.txt")

    frozen = recorder.freeze_on_failure(
        target_id="test_mod.py::test_fail",
        exception_class="ValueError",
        message="bad state",
        stack_frames=["test_mod.py:12:test_fail"],
        frozen_before_teardown=True,
    )
    assert recorder.is_frozen is True
    assert recorder.frozen_capsule is frozen

    # Teardown mutations must NOT modify the frozen capsule
    recorder.record_sync(SyncOpKind.UNLOCK, resource_id=55, site_id=88)
    recorder.record_clock_rng(ClockRngKind.UUID, value_u64=111)
    recorder.record_wire_frame(1, WireProtocol.TCP, WireDirection.OUTBOUND, b"teardown")
    recorder.record_env_var("TEARDOWN", "1")
    recorder.record_file_read("teardown_only.txt")

    flushed_path = recorder.flush_frozen()
    assert flushed_path == cap_path
    decoded = CapsuleV2.read_binary_file(cap_path)
    assert decoded.failure_anchor.frozen_before_teardown is True
    assert decoded.failure_anchor.target_id == "test_mod.py::test_fail"
    assert len(decoded.sync_ring) == 1
    assert len(decoded.clock_rng_entries) == 1
    assert len(decoded.wire_frames) == 1
    assert decoded.env_file_table.env_vars == {"MODE": "ci"}
    assert decoded.env_file_table.workspace_files_read == ["data/a.txt", "data/b.txt"]
    assert decoded.env_file_table.worker_prefix_tests == [
        "test_mod.py::test_pass_1",
        "test_mod.py::test_pass_2",
    ]


# ---------------------------------------------------------------------------
# 3. Always-On Pytest Installer (install_pytest.py)
# ---------------------------------------------------------------------------


def test_install_pytest_always_on_conftest_empty_and_existing(tmp_path: Path) -> None:
    cap_dir = str(tmp_path / "capsules")

    # Empty directory
    empty_dir = tmp_path / "empty_proj"
    empty_dir.mkdir()
    res1 = install_pytest_always_on(empty_dir, mode="conftest", capsule_dir=cap_dir)
    assert res1["changed"] is True
    assert res1["installed"] is True
    assert res1["mode"] == "conftest"
    conftest = empty_dir / "conftest.py"
    text1 = conftest.read_text(encoding="utf-8")
    assert MARKER_START in text1 and MARKER_END in text1
    compile(text1, str(conftest), "exec")

    # Idempotent second call
    res2 = install_pytest_always_on(empty_dir, mode="conftest", capsule_dir=cap_dir)
    assert res2["changed"] is False
    assert conftest.read_text(encoding="utf-8") == text1
    assert pytest_always_on_status(empty_dir)["conftest_installed"] is True

    # Uninstall deletes rewind-only conftest.py
    un_res = uninstall_pytest_always_on(empty_dir)
    assert un_res["changed"] is True
    assert un_res["installed"] is False
    assert not conftest.exists()

    # Existing user conftest.py preserved across install/uninstall
    user_proj = tmp_path / "user_proj"
    user_proj.mkdir()
    user_conftest = user_proj / "conftest.py"
    user_code = "import pytest\n\n@pytest.fixture\ndef sample_val():\n    return 42\n"
    user_conftest.write_text(user_code, encoding="utf-8")

    res_u1 = install_pytest_always_on(user_proj, mode="conftest")
    assert res_u1["changed"] is True
    res_u2 = install_pytest_always_on(user_proj, mode="conftest")
    assert res_u2["changed"] is False

    un_u = uninstall_pytest_always_on(user_proj)
    assert un_u["changed"] is True
    assert user_conftest.exists()
    assert user_conftest.read_text(encoding="utf-8") == user_code


def test_install_pytest_always_on_pyproject_variants(tmp_path: Path) -> None:
    def _assert_valid_toml(text: str) -> dict[str, Any] | None:
        if _tomllib is not None:
            return _tomllib.loads(text)
        return None

    # 1. Missing pyproject.toml
    p1 = tmp_path / "missing_toml"
    p1.mkdir()
    st1 = install_pytest_always_on(p1, mode="pyproject", capsule_dir=str(p1 / "caps"))
    assert st1["changed"] is True
    assert st1["pyproject_installed"] is True
    toml1 = (p1 / "pyproject.toml").read_text(encoding="utf-8")
    parsed1 = _assert_valid_toml(toml1)
    if parsed1 is not None:
        assert "--rewind-always-on" in parsed1["tool"]["pytest"]["ini_options"]["addopts"]
        assert parsed1["tool"]["rewindpy"]["always_on"] is True
    assert install_pytest_always_on(p1, mode="pyproject", capsule_dir=str(p1 / "caps"))["changed"] is False
    assert uninstall_pytest_always_on(p1)["pyproject_installed"] is False
    _assert_valid_toml((p1 / "pyproject.toml").read_text(encoding="utf-8"))

    # 2. Existing pyproject.toml with string addopts = "-q"
    p2 = tmp_path / "str_addopts"
    p2.mkdir()
    (p2 / "pyproject.toml").write_text(
        '[project]\nname = "demo"\n\n[tool.pytest.ini_options]\naddopts = "-q"\n',
        encoding="utf-8",
    )
    assert install_pytest_always_on(p2, mode="pyproject")["changed"] is True
    assert install_pytest_always_on(p2, mode="pyproject")["changed"] is False
    toml2 = (p2 / "pyproject.toml").read_text(encoding="utf-8")
    parsed2 = _assert_valid_toml(toml2)
    if parsed2 is not None:
        assert "-q" in parsed2["tool"]["pytest"]["ini_options"]["addopts"]
        assert "--rewind-always-on" in parsed2["tool"]["pytest"]["ini_options"]["addopts"]
    assert uninstall_pytest_always_on(p2)["changed"] is True
    toml2_after = (p2 / "pyproject.toml").read_text(encoding="utf-8")
    parsed2_after = _assert_valid_toml(toml2_after)
    if parsed2_after is not None:
        assert parsed2_after["tool"]["pytest"]["ini_options"]["addopts"] == "-q"

    # 3. Existing pyproject.toml with array addopts = ["-q"]
    p3 = tmp_path / "arr_addopts"
    p3.mkdir()
    (p3 / "pyproject.toml").write_text(
        '[tool.pytest.ini_options]\naddopts = ["-q"]\n',
        encoding="utf-8",
    )
    assert install_pytest_always_on(p3, mode="pyproject")["changed"] is True
    assert install_pytest_always_on(p3, mode="pyproject")["changed"] is False
    toml3 = (p3 / "pyproject.toml").read_text(encoding="utf-8")
    parsed3 = _assert_valid_toml(toml3)
    if parsed3 is not None:
        assert parsed3["tool"]["pytest"]["ini_options"]["addopts"] == ["-q", "--rewind-always-on"]
    assert uninstall_pytest_always_on(p3)["changed"] is True
    toml3_after = (p3 / "pyproject.toml").read_text(encoding="utf-8")
    parsed3_after = _assert_valid_toml(toml3_after)
    if parsed3_after is not None:
        assert parsed3_after["tool"]["pytest"]["ini_options"]["addopts"] == ["-q"]


# ---------------------------------------------------------------------------
# 4. SOTA Detectors & patch.py Opt-In Hooks
# ---------------------------------------------------------------------------


def test_free_threaded_detector_and_conflict_amplifier() -> None:
    assert isinstance(is_free_threaded_python(), bool)

    delays_a: list[float] = []
    delays_b: list[float] = []
    amp_a = FreeThreadedConflictAmplifier(seed=77, max_delay_us=100, force_enable=True, sleep_fn=delays_a.append)
    amp_b = FreeThreadedConflictAmplifier(seed=77, max_delay_us=100, force_enable=True, sleep_fn=delays_b.append)

    for site in ("s1", "s2", "s1"):
        amp_a.on_conflict_site(site)
        amp_b.on_conflict_site(site)

    assert delays_a == delays_b
    assert len(delays_a) == 3
    assert all(0.0 <= d <= 100e-6 for d in delays_a)
    assert amp_a.total_conflicts == 3
    assert amp_a.conflict_counts == {"s1": 2, "s2": 1}


def test_sql_select_lacks_top_level_order_by_cases() -> None:
    assert sql_select_lacks_top_level_order_by("SELECT * FROM users") is True
    assert sql_select_lacks_top_level_order_by("SELECT * FROM users ORDER BY id") is False
    assert sql_select_lacks_top_level_order_by("SELECT * FROM (SELECT * FROM t ORDER BY id)") is True
    assert sql_select_lacks_top_level_order_by("SELECT * FROM t -- ORDER BY id") is True
    assert sql_select_lacks_top_level_order_by("SELECT * FROM t /* ORDER BY id */") is True
    assert sql_select_lacks_top_level_order_by("SELECT 'ORDER BY' FROM t") is True
    assert sql_select_lacks_top_level_order_by("WITH cte AS (SELECT id FROM t ORDER BY id) SELECT * FROM cte") is True
    assert sql_select_lacks_top_level_order_by("WITH cte AS (SELECT id FROM t) SELECT * FROM cte ORDER BY id") is False
    assert sql_select_lacks_top_level_order_by("INSERT INTO t VALUES (1)") is False
    assert sql_select_lacks_top_level_order_by("PRAGMA journal_mode=WAL") is False


def test_sql_row_shuffler_and_wal_residue_detector(tmp_path: Path) -> None:
    db_file = tmp_path / "test.db"

    def _run_queries(seed: int) -> tuple[list[int], list[int]]:
        with sota_context(sql_row_shuffle=True, seed=seed):
            patch.install_patches()
            conn = sqlite3.connect(str(db_file))
            try:
                ordered = [r[0] for r in conn.execute("SELECT id FROM items ORDER BY id").fetchall()]
                unordered = [r[0] for r in conn.execute("SELECT id FROM items").fetchall()]
                return ordered, unordered
            finally:
                conn.close()
                patch.uninstall_patches()

    # Seed DB cleanly before enabling SOTA
    init_conn = sqlite3.connect(str(db_file))
    init_conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY)")
    init_conn.executemany("INSERT INTO items (id) VALUES (?)", [(i,) for i in range(20)])
    init_conn.commit()
    init_conn.close()

    ord1, unord1_a = _run_queries(101)
    ord2, unord1_b = _run_queries(101)
    ord3, unord2 = _run_queries(202)

    expected = list(range(20))
    assert ord1 == expected
    assert ord2 == expected
    assert ord3 == expected
    assert sorted(unord1_a) == expected
    assert unord1_a == unord1_b
    assert unord1_a != expected
    assert unord1_a != unord2

    # SQLite WAL residue + uncommitted transaction detection
    wal_db = tmp_path / "wal_test.db"
    with sota_context(detect_wal_residue=True):
        patch.install_patches()
        wconn = sqlite3.connect(str(wal_db))
        try:
            wconn.execute("CREATE TABLE t (x INT)")
            wconn.commit()
            wconn.execute("INSERT INTO t (x) VALUES (1)")  # uncommitted in_transaction
            wal_file = Path(f"{wal_db}-wal")
            wal_file.write_bytes(b"wal-bytes")
            findings = get_active_wal_detector().check_test_boundary("test_wal")
            detectors = {f.detector for f in findings}
            assert "sqlite_uncommitted_transaction" in detectors
            assert "sqlite_wal_residue" in detectors
            wconn.rollback()
        finally:
            wconn.close()
            patch.uninstall_patches()


def test_fs_case_mismatch_detector_zero_fp(tmp_path: Path) -> None:
    target = tmp_path / "Config.JSON"
    target.write_text('{"ok": true}', encoding="utf-8")

    det = FsCaseMismatchDetector()
    # Exact match -> None (0 FP)
    assert det.check_path(target) is None
    # Non-existent file -> None (0 FP)
    assert det.check_path(tmp_path / "brand_new.txt") is None
    # Case mismatch -> exact finding
    mismatch = det.check_path(tmp_path / "config.json", loc="test.py:10")
    assert mismatch is not None
    assert mismatch.detector == "fs_case_mismatch"
    assert mismatch.details["requested"] == "config.json"
    assert mismatch.details["actual"] == "Config.JSON"

    # Also verify patch.py open() hook triggers FsCaseMismatchDetector when enabled
    with sota_context(detect_fs_case_mismatch=True):
        patch.install_patches()
        try:
            try:
                with open(tmp_path / "config.json", "r", encoding="utf-8"):
                    pass
            except FileNotFoundError:
                # On case-sensitive Linux, hook runs before OS open raises FileNotFoundError.
                pass
            findings = get_active_fs_case_detector().findings
            assert any(
                f.details.get("requested") == "config.json" and f.details.get("actual") == "Config.JSON"
                for f in findings
            )
        finally:
            patch.uninstall_patches()


def test_async_ecosystem_detectors_and_virtual_clock_bridges() -> None:
    det = AsyncEcosystemDetectors()

    # 1. Unclosed async generator detection & clean hook uninstall
    orig_hooks = sys.get_asyncgen_hooks()

    async def _sample_agen():
        yield 1
        yield 2

    async def _run_agen() -> Any:
        # Install inside the running loop so our hook chains onto asyncio's loop hook.
        det.install_asyncgen_hooks()
        ag = _sample_agen()
        assert await ag.__anext__() == 1
        unclosed = det.check_unclosed_asyncgens()
        assert len(unclosed) == 1
        assert unclosed[0].detector == "unclosed_asyncgen"
        await ag.aclose()
        assert det.check_unclosed_asyncgens() == []
        det.uninstall_asyncgen_hooks()

    asyncio.run(_run_agen())
    assert sys.get_asyncgen_hooks() == orig_hooks

    # 2. Unawaited coroutine warning capture
    async def _never_awaited() -> int:
        return 123

    with det.capture_unawaited_warnings() as captured:
        coro = _never_awaited()
        del coro
    assert any(f.detector == "unawaited_coroutine" for f in captured)

    # 3. Cross-event-loop affinity
    loop1 = asyncio.new_event_loop()
    loop2 = asyncio.new_event_loop()
    try:
        assert det.check_loop_affinity(object(), loop1, loop1, name="q") is None
        loop_finding = det.check_loop_affinity(object(), loop1, loop2, name="q")
        assert loop_finding is not None
        assert loop_finding.detector == "cross_event_loop_affinity"
    finally:
        loop1.close()
        loop2.close()

    # 4. AsyncSessionConcurrencyGuard
    guard = AsyncSessionConcurrencyGuard()
    sess = object()
    with guard.guard_op(sess, "taskA", "select") as f_outer:
        assert f_outer is None
        # Same owner re-entrant -> 0 FP
        assert guard.enter_op(sess, "taskA", "nested") is None
        guard.exit_op(sess, "taskA")
        # Distinct owner overlap -> flagged
        f_overlap = guard.enter_op(sess, "taskB", "update")
        assert f_overlap is not None
        assert f_overlap.detector == "sqlalchemy_concurrent_session"
        guard.exit_op(sess, "taskB")

    # 5. BackgroundTasksTeardownDetector
    bg = BackgroundTasksTeardownDetector()
    bg.register_task("t_done", "cleanup")
    bg.mark_completed("t_done")
    bg.register_task("t_pending", "send_webhook")
    bg_findings = bg.check_teardown("teardown")
    assert len(bg_findings) == 1
    assert bg_findings[0].detector == "fastapi_background_task_teardown_race"
    assert bg_findings[0].details["task_id"] == "t_pending"

    # 6. RedisPubSubRaceDetector (unconfirmed race vs confirmed 0 FP)
    pubsub = RedisPubSubRaceDetector()
    pubsub.on_subscribe("events:race", loc="sub.py:5")
    race_finding = pubsub.on_publish("events:race", loc="pub.py:9")
    assert race_finding is not None
    assert race_finding.detector == "redis_pubsub_unconfirmed_race"

    pubsub.on_subscribe("events:safe", loc="sub.py:12")
    pubsub.on_subscribe_confirmed("events:safe")
    assert pubsub.on_publish("events:safe", loc="pub.py:15") is None

    # 7. Virtual clock bridges
    uv_bridge = UvloopClockBridge(initial_ns=1_000_000_000)
    anyio_bridge = AnyioClockBridge(initial_ns=0)
    trio_bridge = TrioClockBridge(initial_ns=2_000_000_000)
    trio_bridge.start_clock()
    assert trio_bridge.current_time() == pytest.approx(2.0)
    assert trio_bridge.deadline_to_sleep_time(5.5) == pytest.approx(3.5)
    trio_bridge.advance(1.5)
    assert trio_bridge.current_time() == pytest.approx(3.5)

    async def _run_bridges() -> None:
        await uv_bridge.sleep(0.25)
        await anyio_bridge.sleep(0.75)

    asyncio.run(_run_bridges())
    assert uv_bridge.current_time() == pytest.approx(1.25)
    assert anyio_bridge.current_time() == pytest.approx(0.75)


def test_fixture_and_mock_residue_tracker_and_ml_seeding() -> None:
    tracker = FixtureAndMockResidueTracker()
    shared_fixture = {"count": 1}
    fake_mod_name = "__rewind_test_leaked_mod__"
    target_ns = SimpleNamespace(value=10)

    before = tracker.snapshot(fixture_values={"shared": shared_fixture})
    patcher = mock.patch.object(target_ns, "value", 99)
    try:
        shared_fixture["leaked"] = True
        sys.modules[fake_mod_name] = types.ModuleType(fake_mod_name)
        patcher.start()
        after = tracker.snapshot(fixture_values={"shared": shared_fixture})
        findings = tracker.diff_and_attribute(
            before, after, polluter_nodeid="tests/test_x.py::test_polluter"
        )
    finally:
        patcher.stop()
        sys.modules.pop(fake_mod_name, None)

    by_det = {f.detector: f for f in findings}
    assert "fixture_residue" in by_det
    assert "sys_modules_residue" in by_det
    assert "mock_residue" in by_det
    assert all(f.location == "tests/test_x.py::test_polluter" for f in findings)

    # seed_ml_libraries(42, pin_threads=True)
    pin_keys = (
        "OMP_NUM_THREADS",
        "OPENBLAS_NUM_THREADS",
        "MKL_NUM_THREADS",
        "NUMEXPR_NUM_THREADS",
        "POLARS_MAX_THREADS",
        "TOKENIZERS_PARALLELISM",
    )
    saved_env = {k: os.environ.get(k) for k in pin_keys}
    try:
        summary = seed_ml_libraries(42, pin_threads=True)
        assert summary["seed"] == 42
        assert summary["thread_env"]["OMP_NUM_THREADS"] == "1"
        assert os.environ["OMP_NUM_THREADS"] == "1"
        assert os.environ["TOKENIZERS_PARALLELISM"] == "false"
    finally:
        for k, prev in saved_env.items():
            if prev is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = prev


def test_boundary_chaos_controllers_and_wireframe_roundtrip() -> None:
    # 1. deterministic_uuid7
    ts = 1_700_000_000_123
    u1 = deterministic_uuid7(timestamp_ms=ts, seed=7)
    u2 = deterministic_uuid7(timestamp_ms=ts, seed=7)
    u3 = deterministic_uuid7(timestamp_ms=ts, seed=8)
    assert u1.version == 7
    assert u1.variant == uuid.RFC_4122
    assert u1 == u2
    assert u1 != u3

    # 2. TimezoneChaosController
    tz_ctrl = TimezoneChaosController()
    saved_tz = os.environ.get("TZ")
    try:
        picked_tz = tz_ctrl.apply(seed=5)
        assert picked_tz in TimezoneChaosController.TIMEZONES
        assert os.environ["TZ"] == picked_tz
    finally:
        tz_ctrl.restore()
    assert os.environ.get("TZ") == saved_tz

    # 3. LocaleChaosController
    loc_ctrl = LocaleChaosController()
    try:
        picked_loc = loc_ctrl.apply(seed=3)
        assert picked_loc in LocaleChaosController.LOCALES
        assert LocaleChaosController.decimal_separator("de_DE.UTF-8") == ","
        assert LocaleChaosController.decimal_separator("C") == "."
    finally:
        loc_ctrl.restore()

    # 4. FsChaosController short reads and short writes
    class _MemStream:
        def __init__(self, payload: bytes) -> None:
            self.data = bytearray(payload)
            self.pos = 0
            self.writes: list[bytes] = []

        def read(self, n: int = -1) -> bytes:
            if n < 0:
                chunk = bytes(self.data[self.pos :])
                self.pos = len(self.data)
                return chunk
            chunk = bytes(self.data[self.pos : self.pos + n])
            self.pos += len(chunk)
            return chunk

        def write(self, b: bytes) -> int:
            self.writes.append(bytes(b))
            return len(b)

    fs_ctrl = FsChaosController(seed=9)
    stream = _MemStream(b"0123456789abcdef")
    wrapped = fs_ctrl.wrap_file(stream)
    first_chunk = wrapped.read(16)
    assert 1 <= len(first_chunk) < 16
    written = wrapped.write(b"ABCDEFGHIJKLMNOP")
    assert 1 <= written <= 16

    # 5. DnsChaosController deterministic reordering & transient gaierror
    dns_a = DnsChaosController(seed=11)
    dns_b = DnsChaosController(seed=11)
    dns_c = DnsChaosController(seed=22)
    addrs = [(socket.AF_INET, socket.SOCK_STREAM, 6, "", (f"10.0.0.{i}", 80)) for i in range(6)]
    res_a = dns_a.perturb_getaddrinfo("example.com", 80, addrs)
    res_b = dns_b.perturb_getaddrinfo("example.com", 80, addrs)
    res_c = dns_c.perturb_getaddrinfo("example.com", 80, addrs)
    assert res_a == res_b
    assert sorted(res_a) == sorted(addrs)
    assert res_a != res_c
    with pytest.raises(socket.gaierror):
        dns_a.perturb_getaddrinfo("example.com", 80, addrs, inject_transient_error=True)

    # 6. WireFrameNetController record -> CapsuleV2 binary round-trip -> replay
    set_active_capsule_recorder(None)
    wire_ctrl = get_active_wire_controller()
    wire_ctrl.clear()
    wire_ctrl.record(10, WireProtocol.TCP, WireDirection.OUTBOUND, b"REQ1")
    wire_ctrl.record(10, WireProtocol.TCP, WireDirection.INBOUND, b"RESP1")
    wire_ctrl.record(10, WireProtocol.TCP, WireDirection.INBOUND, b"RESP2")

    cap = CapsuleV2(wire_frames=wire_ctrl.recorded_frames)
    decoded = CapsuleV2.decode_binary(cap.encode_binary())

    replay_ctrl = WireFrameNetController()
    replay_ctrl.load_replay_frames(decoded.wire_frames)
    assert replay_ctrl.next_replay_payload(10, WireProtocol.TCP) == b"RESP1"
    assert replay_ctrl.next_replay_payload(10, WireProtocol.TCP) == b"RESP2"
    assert replay_ctrl.next_replay_payload(10, WireProtocol.TCP) is None


def test_default_off_invariance(tmp_path: Path) -> None:
    cfg = SotaRuntimeConfig()
    assert cfg.any_enabled is False
    set_sota_config(cfg)
    assert is_sota_enabled() is False

    db_file = tmp_path / "plain.db"
    sample_file = tmp_path / "Sample.txt"
    sample_file.write_text("hello", encoding="utf-8")

    patch.install_patches()
    try:
        conn = sqlite3.connect(str(db_file))
        assert type(conn) is sqlite3.Connection
        conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
        conn.executemany("INSERT INTO t (id) VALUES (?)", [(i,) for i in range(10)])
        rows = [r[0] for r in conn.execute("SELECT id FROM t").fetchall()]
        assert rows == list(range(10))
        conn.close()

        with open(sample_file, "r", encoding="utf-8") as fh:
            assert fh.read() == "hello"
        assert get_active_fs_case_detector().findings == []
    finally:
        patch.uninstall_patches()


# ---------------------------------------------------------------------------
# 5. Pytest Plugin Always-On Hooks (pytest_plugin.py)
# ---------------------------------------------------------------------------


class _DummyConfig:
    def __init__(self, rootpath: Path, options: dict[str, Any] | None = None) -> None:
        self.rootpath = rootpath
        self._options = dict(options or {})
        self.markers: list[str] = []

    def getoption(self, name: str, default: Any = None) -> Any:
        return self._options.get(name, default)

    def addinivalue_line(self, name: str, line: str) -> None:
        self.markers.append(f"{name}:{line}")


class _DummyItem:
    def __init__(self, nodeid: str, config: _DummyConfig, path: Path) -> None:
        self.nodeid = nodeid
        self.config = config
        self.path = path
        self.obj = None

    def get_closest_marker(self, name: str) -> None:
        return None


def _drive_makereport(item: Any, call: Any, rep: Any) -> None:
    gen = pytest_plugin.pytest_runtest_makereport(item, call)
    next(gen)
    try:
        gen.send(SimpleNamespace(get_result=lambda: rep))
    except StopIteration:
        pass


def test_pytest_plugin_always_on_helpers_and_lifecycle(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("REWIND_ALWAYS_ON", raising=False)
    monkeypatch.delenv("REWIND_CAPSULE_DIR", raising=False)
    monkeypatch.delenv("REWIND_CHECK_STATE_LEAK", raising=False)
    monkeypatch.delenv("REWIND_CHECK_STATIC_MUTATION", raising=False)

    cap_dir = tmp_path / "caps"
    cfg_off = _DummyConfig(tmp_path, {"--rewind-always-on": False})
    assert pytest_plugin._is_always_on_enabled(cfg_off) is False  # type: ignore[arg-type]

    monkeypatch.setenv("REWIND_ALWAYS_ON", "1")
    assert pytest_plugin._is_always_on_enabled(cfg_off) is True  # type: ignore[arg-type]
    monkeypatch.delenv("REWIND_ALWAYS_ON", raising=False)

    cfg = _DummyConfig(
        tmp_path,
        {
            "--rewind-always-on": True,
            "--rewind-capsule-dir": str(cap_dir),
        },
    )
    assert pytest_plugin._is_always_on_enabled(cfg) is True  # type: ignore[arg-type]
    pytest_plugin.pytest_configure(cfg)  # type: ignore[arg-type]
    try:
        # 1. Passing test: 0 files written & stale capsule removed
        pass_item = _DummyItem("tests/test_demo.py::test_pass", cfg, tmp_path / "tests" / "test_demo.py")
        pass_cap = pytest_plugin._capsule_path_for_item(pass_item)  # type: ignore[arg-type]
        pass_cap.parent.mkdir(parents=True, exist_ok=True)
        pass_cap.write_bytes(b"stale")

        pytest_plugin.pytest_runtest_setup(pass_item)  # type: ignore[arg-type]
        rec = get_active_capsule_recorder()
        assert rec is not None
        rec.record_sync(SyncOpKind.LOCK, resource_id=1)

        _drive_makereport(
            pass_item,
            SimpleNamespace(excinfo=None),
            SimpleNamespace(when="setup", failed=False),
        )
        _drive_makereport(
            pass_item,
            SimpleNamespace(excinfo=None),
            SimpleNamespace(when="call", failed=False),
        )
        _drive_makereport(
            pass_item,
            SimpleNamespace(excinfo=None),
            SimpleNamespace(when="teardown", failed=False),
        )
        assert not pass_cap.exists()
        assert get_active_capsule_recorder() is None

        # 2. Failing test in call: freezes BEFORE teardown & writes valid capsule-v2.bin
        fail_item = _DummyItem("tests/test_demo.py::test_fail", cfg, tmp_path / "tests" / "test_demo.py")
        fail_cap = pytest_plugin._capsule_path_for_item(fail_item)  # type: ignore[arg-type]

        pytest_plugin.pytest_runtest_setup(fail_item)  # type: ignore[arg-type]
        rec = get_active_capsule_recorder()
        assert rec is not None
        rec.record_sync(SyncOpKind.LOCK, resource_id=99, site_id=5)

        _drive_makereport(
            fail_item,
            SimpleNamespace(excinfo=None),
            SimpleNamespace(when="setup", failed=False),
        )

        try:
            raise ValueError("boom")
        except ValueError as exc:
            exc_info = SimpleNamespace(
                typename="ValueError",
                value=exc,
                tb=exc.__traceback__,
            )

        _drive_makereport(
            fail_item,
            SimpleNamespace(excinfo=exc_info),
            SimpleNamespace(when="call", failed=True),
        )
        assert rec.is_frozen is True
        assert fail_cap.is_file()

        # Teardown side effects must not alter the already-frozen capsule
        rec.record_sync(SyncOpKind.UNLOCK, resource_id=99, site_id=6)
        _drive_makereport(
            fail_item,
            SimpleNamespace(excinfo=None),
            SimpleNamespace(when="teardown", failed=False),
        )
        assert get_active_capsule_recorder() is None

        decoded = CapsuleV2.read_binary_file(fail_cap)
        assert decoded.failure_anchor.frozen_before_teardown is True
        assert decoded.failure_anchor.target_id == "tests/test_demo.py::test_fail"
        assert decoded.failure_anchor.exception_class == "ValueError"
        assert decoded.failure_anchor.message == "boom"
        assert len(decoded.failure_anchor.stack_frames) >= 1
        assert len(decoded.sync_ring) == 1
        assert decoded.env_file_table.worker_prefix_tests == ["tests/test_demo.py::test_pass"]
    finally:
        pytest_plugin.pytest_unconfigure(cfg)  # type: ignore[arg-type]
