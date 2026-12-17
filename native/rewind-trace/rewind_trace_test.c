#include "rewind_trace.c"

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define CHECK(cond)                                                           \
    do {                                                                      \
        if (!(cond)) {                                                        \
            fprintf(stderr, "CHECK failed (%s:%d): %s\n", __FILE__, __LINE__, \
                    #cond);                                                   \
            abort();                                                          \
        }                                                                     \
    } while (0)

typedef struct {
    const char *path;
    bool ready_result;
} ConcurrentEmitArgs;

static void *concurrent_emit_worker(void *arg) {
    ConcurrentEmitArgs *args = (ConcurrentEmitArgs *)arg;
    args->ready_result = rewind_trace_sink_ready();
    if (args->ready_result) {
        rewind_trace_emit(REWIND_TRACE_OP_OPEN, args->path);
    }
    return NULL;
}

typedef struct {
    int sink_fd;
    int iterations;
} StressDupArgs;

static void *stress_failed_dup2_worker(void *arg) {
    StressDupArgs *args = (StressDupArgs *)arg;
    for (int i = 0; i < args->iterations; i++) {
#if defined(__APPLE__)
        int rc = rewind_dup2(-1, args->sink_fd);
#else
        int rc = dup2(-1, args->sink_fd);
#endif
        CHECK(rc == -1);
    }
    return NULL;
}

static bool trace_file_contains_path(const char *file_path,
                                     const char *needle,
                                     uint32_t *out_flags) {
    int fd = rewind_raw_open(file_path, O_RDONLY, 0);
    CHECK(fd >= 0);

    RewindTraceRingHeader hdr;
    CHECK(rewind_pread_exact(fd, &hdr, sizeof(hdr), 0));
    CHECK(memcmp(hdr.magic, REWIND_TRACE_MAGIC, REWIND_TRACE_MAGIC_LEN) == 0);
    if (out_flags != NULL) {
        *out_flags = hdr.flags;
    }

    struct stat st;
    CHECK(fstat(fd, &st) == 0);
    CHECK((size_t)st.st_size >= sizeof(hdr));
    size_t payload = (size_t)st.st_size - sizeof(hdr);
    CHECK(payload % sizeof(RewindTraceSlot) == 0);

    size_t n_slots = payload / sizeof(RewindTraceSlot);
    size_t needle_len = strlen(needle);
    bool found = false;

    char assembled[4096];
    size_t assembled_len = 0u;
    uint32_t active_pid = 0u;
    uint64_t active_id = 0u;
    bool in_chain = false;

    for (size_t i = 0; i < n_slots; i++) {
        RewindTraceSlot slot;
        CHECK(rewind_pread_exact(fd, &slot, sizeof(slot),
                                 (off_t)(sizeof(hdr) + i * sizeof(slot))));
        if ((slot.flags & REWIND_TRACE_FLAG_COMMITTED) == 0 ||
            (slot.flags & REWIND_TRACE_FLAG_IN_PROGRESS) != 0) {
            continue;
        }
        CHECK(slot.path_len <= REWIND_TRACE_SLOT_PATH_CAP);
        bool has_more = (slot.flags & REWIND_TRACE_FLAG_MORE) != 0;
        if (slot.opcode == REWIND_TRACE_OP_CONT) {
            if (!in_chain || slot.pid != active_pid || slot.event_id != active_id) {
                continue;
            }
            if (assembled_len + slot.path_len <= sizeof(assembled)) {
                memcpy(assembled + assembled_len, slot.path, slot.path_len);
                assembled_len += slot.path_len;
            }
        } else {
            active_pid = slot.pid;
            active_id = slot.event_id;
            assembled_len = slot.path_len;
            memcpy(assembled, slot.path, slot.path_len);
            in_chain = true;
        }

        if (!has_more && in_chain) {
            in_chain = false;
            const void *nul = memchr(assembled, '\0', assembled_len);
            size_t req_len = nul != NULL
                                 ? (size_t)((const char *)nul - assembled)
                                 : assembled_len;
            if (req_len == needle_len && memcmp(assembled, needle, needle_len) == 0) {
                found = true;
                break;
            }
        }
    }

    (void)rewind_raw_close(fd);
    return found;
}

#if defined(__APPLE__)
#define TEST_CLOSE(fd) rewind_close(fd)
#define TEST_DUP2(oldfd, newfd) rewind_dup2(oldfd, newfd)
#define TEST_OPEN(p, flags) rewind_open(p, flags)
#define TEST_OPEN_MODE(p, flags, mode) rewind_open(p, flags, mode)
#define TEST_OPENAT(dfd, p, flags) rewind_openat(dfd, p, flags)
#define TEST_OPENAT_MODE(dfd, p, flags, mode) rewind_openat(dfd, p, flags, mode)
#define TEST_FOPEN(p, mode) rewind_fopen(p, mode)
#define TEST_STAT(p, st) rewind_stat(p, st)
#define TEST_LSTAT(p, st) rewind_lstat(p, st)
#define TEST_RENAME(oldp, newp) rewind_rename(oldp, newp)
#define TEST_RENAMEAT(odfd, oldp, ndfd, newp) rewind_renameat(odfd, oldp, ndfd, newp)
#define TEST_POSIX_SPAWN(pid, p, fa, attr, argv, envp) \
    rewind_posix_spawn(pid, p, fa, attr, argv, envp)
#define TEST_POSIX_SPAWNP(pid, f, fa, attr, argv, envp) \
    rewind_posix_spawnp(pid, f, fa, attr, argv, envp)
#define TEST_SPAWN_FA_INIT(fa) rewind_posix_spawn_file_actions_init(fa)
#define TEST_SPAWN_FA_DESTROY(fa) rewind_posix_spawn_file_actions_destroy(fa)
#define TEST_SPAWN_FA_ADDOPEN(fa, fd, p, fl, m) \
    rewind_posix_spawn_file_actions_addopen(fa, fd, p, fl, m)
#define TEST_SPAWN_FA_ADDCHDIR_NP(fa, p) rewind_posix_spawn_file_actions_addchdir_np(fa, p)
#define TEST_SPAWN_FA_ADDFCHDIR_NP(fa, fd) rewind_posix_spawn_file_actions_addfchdir_np(fa, fd)
#else
#define TEST_CLOSE(fd) close(fd)
#define TEST_DUP2(oldfd, newfd) dup2(oldfd, newfd)
#define TEST_OPEN(p, flags) open(p, flags)
#define TEST_OPEN_MODE(p, flags, mode) open(p, flags, mode)
#define TEST_OPENAT(dfd, p, flags) openat(dfd, p, flags)
#define TEST_OPENAT_MODE(dfd, p, flags, mode) openat(dfd, p, flags, mode)
#define TEST_FOPEN(p, mode) fopen(p, mode)
#define TEST_STAT(p, st) stat(p, st)
#define TEST_LSTAT(p, st) lstat(p, st)
#define TEST_RENAME(oldp, newp) rename(oldp, newp)
#define TEST_RENAMEAT(odfd, oldp, ndfd, newp) renameat(odfd, oldp, ndfd, newp)
#define TEST_POSIX_SPAWN(pid, p, fa, attr, argv, envp) \
    posix_spawn(pid, p, fa, attr, argv, envp)
#define TEST_POSIX_SPAWNP(pid, f, fa, attr, argv, envp) \
    posix_spawnp(pid, f, fa, attr, argv, envp)
#define TEST_SPAWN_FA_INIT(fa) posix_spawn_file_actions_init(fa)
#define TEST_SPAWN_FA_DESTROY(fa) posix_spawn_file_actions_destroy(fa)
#define TEST_SPAWN_FA_ADDOPEN(fa, fd, p, fl, m) \
    posix_spawn_file_actions_addopen(fa, fd, p, fl, m)
#define TEST_SPAWN_FA_ADDCHDIR_NP(fa, p) posix_spawn_file_actions_addchdir_np(fa, p)
#define TEST_SPAWN_FA_ADDFCHDIR_NP(fa, fd) posix_spawn_file_actions_addfchdir_np(fa, fd)
#endif

static void reset_trace_state_for_test(void) {
    int old_tfd = atomic_exchange_explicit(&g_trace_fd, -1, memory_order_acq_rel);
    if (old_tfd >= 0) {
        (void)rewind_raw_close(old_tfd);
    }
    int old_hfd = atomic_exchange_explicit(&g_trace_header_fd, -1, memory_order_acq_rel);
    if (old_hfd >= 0) {
        (void)rewind_raw_close(old_hfd);
    }
    g_shm_ring = NULL;
    g_shm_slot_mask = 0u;
    atomic_store_explicit(&g_trace_fd_writers, 0u, memory_order_relaxed);
    t_trace_fd_writer_depth = 0u;
    t_in_hook = 0;
    atomic_store_explicit(&g_trace_sink_error, false, memory_order_release);
    atomic_store_explicit(&g_file_sink_configured, false, memory_order_release);
    g_dropped_during_fd_swap = false;
    g_trace_file_path[0] = '\0';
    g_trace_file_env_raw[0] = '\0';
    g_trace_file_env_abs[0] = '\0';
    g_is_fork_child = false;
    atomic_store_explicit(&g_file_seq, 0u, memory_order_relaxed);
    for (uint32_t i = 0; i < REWIND_DEDUP_SIZE; i++) {
        atomic_store_explicit(&g_dedup_table[i], 0u, memory_order_relaxed);
    }
    atomic_store_explicit(&g_init_state, 0, memory_order_release);
}

static void test_file_sink_invalidation_after_rename_and_unlink(const char *tmp_dir) {
    /* A. Rename trace file before close(sink_fd): original inode must still be marked INCOMPLETE. */
    reset_trace_state_for_test();
    char rename_base[4096];
    int n = snprintf(rename_base, sizeof(rename_base), "%s/rename_trace.rwtr", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(rename_base));
    CHECK(setenv(REWIND_TRACE_ENV_FILE, rename_base, 1) == 0);
    unsetenv(REWIND_TRACE_ENV_SHM);

    CHECK(rewind_trace_sink_ready());
    rewind_trace_emit(REWIND_TRACE_OP_OPEN, "/tmp/before_rename.txt");
    int sink_fd = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    int hdr_fd = atomic_load_explicit(&g_trace_header_fd, memory_order_acquire);
    CHECK(sink_fd >= 0);
    CHECK(hdr_fd >= 0);
    CHECK(sink_fd != hdr_fd);

    char renamed_path[4096];
    n = snprintf(renamed_path, sizeof(renamed_path), "%s/renamed_trace.rwtr", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(renamed_path));
    CHECK(rename(g_trace_file_path, renamed_path) == 0);

    CHECK(TEST_CLOSE(sink_fd) == 0);
    CHECK(!rewind_trace_sink_ready());
    CHECK(atomic_load_explicit(&g_trace_header_fd, memory_order_acquire) == -1);

    uint32_t hdr_flags = 0u;
    CHECK(trace_file_contains_path(renamed_path, "/tmp/before_rename.txt", &hdr_flags));
    CHECK((hdr_flags & REWIND_TRACE_HDR_FLAG_INCOMPLETE) != 0u);
    CHECK(unlink(renamed_path) == 0);

    /* B. Unlink trace file + failed dup2 + close(header_fd) relocation + close(sink_fd). */
    reset_trace_state_for_test();
    char unlink_base[4096];
    n = snprintf(unlink_base, sizeof(unlink_base), "%s/unlink_trace.rwtr", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(unlink_base));
    CHECK(setenv(REWIND_TRACE_ENV_FILE, unlink_base, 1) == 0);

    CHECK(rewind_trace_sink_ready());
    rewind_trace_emit(REWIND_TRACE_OP_OPEN, "/tmp/before_unlink.txt");
    sink_fd = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    hdr_fd = atomic_load_explicit(&g_trace_header_fd, memory_order_acquire);
    CHECK(sink_fd >= 0 && hdr_fd >= 0);

    int ro_fd = rewind_raw_open(g_trace_file_path, O_RDONLY, 0);
    CHECK(ro_fd >= 0);
    CHECK(unlink(g_trace_file_path) == 0);

    /* Failed dup2(-1, hdr_fd) must leave header_fd intact and trace still active. */
    CHECK(TEST_DUP2(-1, hdr_fd) == -1);
    CHECK(atomic_load_explicit(&g_trace_header_fd, memory_order_acquire) == hdr_fd);
    CHECK(rewind_trace_sink_ready());

    /* Closing hdr_fd must relocate g_trace_header_fd without disabling the sink. */
    CHECK(TEST_CLOSE(hdr_fd) == 0);
    int relocated_hfd = atomic_load_explicit(&g_trace_header_fd, memory_order_acquire);
    CHECK(relocated_hfd >= 0 && relocated_hfd != hdr_fd);
    CHECK(rewind_trace_sink_ready());

    RewindTraceRingHeader hdr;
    CHECK(rewind_pread_exact(ro_fd, &hdr, sizeof(hdr), 0));
    CHECK(hdr.flags == 0u);

    /* Closing sink_fd must mark the unlinked inode INCOMPLETE via the relocated header fd. */
    CHECK(TEST_CLOSE(sink_fd) == 0);
    CHECK(!rewind_trace_sink_ready());
    CHECK(atomic_load_explicit(&g_trace_header_fd, memory_order_acquire) == -1);
    CHECK(rewind_pread_exact(ro_fd, &hdr, sizeof(hdr), 0));
    CHECK((hdr.flags & REWIND_TRACE_HDR_FLAG_INCOMPLETE) != 0u);
    (void)rewind_raw_close(ro_fd);

    /* C. Sink error after unlink must set INCOMPLETE | SINK_ERROR on original inode. */
    reset_trace_state_for_test();
    char err_base[4096];
    n = snprintf(err_base, sizeof(err_base), "%s/err_trace.rwtr", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(err_base));
    CHECK(setenv(REWIND_TRACE_ENV_FILE, err_base, 1) == 0);

    CHECK(rewind_trace_sink_ready());
    ro_fd = rewind_raw_open(g_trace_file_path, O_RDONLY, 0);
    CHECK(ro_fd >= 0);
    CHECK(unlink(g_trace_file_path) == 0);

    rewind_lock_trace_fd();
    rewind_mark_file_sink_error_locked();
    rewind_unlock_trace_fd();

    CHECK(!rewind_trace_sink_ready());
    CHECK(rewind_pread_exact(ro_fd, &hdr, sizeof(hdr), 0));
    CHECK((hdr.flags & (REWIND_TRACE_HDR_FLAG_INCOMPLETE |
                        REWIND_TRACE_HDR_FLAG_SINK_ERROR)) ==
          (REWIND_TRACE_HDR_FLAG_INCOMPLETE | REWIND_TRACE_HDR_FLAG_SINK_ERROR));
    (void)rewind_raw_close(ro_fd);
}

static int g_test_reuse_fd = -1;
static char g_test_reuse_path[4096] = {0};
static int g_test_close_errno = EIO;

static int fake_ambiguous_close_and_reuse(int fd) {
    CHECK(fd == g_test_reuse_fd);
    CHECK(g_test_reuse_path[0] != '\0');
    CHECK(rewind_raw_close(fd) == 0);
    int tmp_fd = rewind_raw_open(g_test_reuse_path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(tmp_fd >= 0);
    if (tmp_fd != fd) {
#if defined(__APPLE__)
        CHECK(dup2(tmp_fd, fd) == fd);
#else
        rewind_real_dup2_t real_dup2 = resolve_real_dup2();
        CHECK(real_dup2 != NULL);
        CHECK(real_dup2(tmp_fd, fd) == fd);
#endif
        CHECK(rewind_raw_close(tmp_fd) == 0);
    }
    CHECK(fcntl(fd, F_GETFD) >= 0);
    errno = g_test_close_errno;
    return -1;
}

static void test_ambiguous_close_failure_does_not_adopt_reused_fd(const char *tmp_dir) {
    /* A. Ambiguous close(sink_fd) failure after fd reuse must disable sink and mark trace incomplete
     *    without adopting or writing into the unrelated reused fd. */
    reset_trace_state_for_test();
    char base_a[4096];
    int n = snprintf(base_a, sizeof(base_a), "%s/ambig_sink.rwtr", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(base_a));
    CHECK(setenv(REWIND_TRACE_ENV_FILE, base_a, 1) == 0);
    unsetenv(REWIND_TRACE_ENV_SHM);

    CHECK(rewind_trace_sink_ready());
    rewind_trace_emit(REWIND_TRACE_OP_OPEN, "/tmp/before_ambig_close.txt");
    int sink_fd = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    int hdr_fd = atomic_load_explicit(&g_trace_header_fd, memory_order_acquire);
    CHECK(sink_fd >= 0 && hdr_fd >= 0 && sink_fd != hdr_fd);

    /* Direct guard check: fd_definitely_intact == false must never restore even an open fd. */
    rewind_maybe_restore_trace_fd(hdr_fd, false);
    CHECK(atomic_load_explicit(&g_trace_fd, memory_order_acquire) == sink_fd);

    n = snprintf(g_test_reuse_path, sizeof(g_test_reuse_path), "%s/reused_sink_target.txt", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(g_test_reuse_path));
    g_test_reuse_fd = sink_fd;
    g_test_close_errno = EIO;

    errno = 0;
    int close_rc = rewind_close_impl(sink_fd, fake_ambiguous_close_and_reuse);
    int close_err = errno;
    CHECK(close_rc == -1);
    CHECK(close_err == EIO);
    CHECK(atomic_load_explicit(&g_trace_fd, memory_order_acquire) == -1);
    CHECK(atomic_load_explicit(&g_trace_header_fd, memory_order_acquire) == -1);
    CHECK(atomic_load_explicit(&g_trace_sink_error, memory_order_acquire));
    CHECK(!rewind_trace_sink_ready());

    /* Further emits must be dropped and must NEVER write into the reused fd. */
    rewind_trace_emit(REWIND_TRACE_OP_OPEN, "/tmp/after_ambig_close.txt");

    uint32_t hdr_flags = 0u;
    CHECK(trace_file_contains_path(g_trace_file_path, "/tmp/before_ambig_close.txt", &hdr_flags));
    CHECK(!trace_file_contains_path(g_trace_file_path, "/tmp/after_ambig_close.txt", NULL));
    CHECK((hdr_flags & REWIND_TRACE_HDR_FLAG_INCOMPLETE) != 0u);

    struct stat reused_st;
    CHECK(fcntl(sink_fd, F_GETFD) >= 0);
    CHECK(fstat(sink_fd, &reused_st) == 0);
    CHECK(reused_st.st_size == 0);
    CHECK(rewind_raw_close(sink_fd) == 0);
    CHECK(unlink(g_test_reuse_path) == 0);
    CHECK(unlink(g_trace_file_path) == 0);

    /* B. Ambiguous close(hdr_fd) failure with backup header fd must relocate to backup_header_fd
     *    instead of trusting F_GETFD on the reused hdr_fd. */
    reset_trace_state_for_test();
    char base_b[4096];
    n = snprintf(base_b, sizeof(base_b), "%s/ambig_hdr_backup.rwtr", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(base_b));
    CHECK(setenv(REWIND_TRACE_ENV_FILE, base_b, 1) == 0);

    CHECK(rewind_trace_sink_ready());
    rewind_trace_emit(REWIND_TRACE_OP_OPEN, "/tmp/before_hdr_ambig.txt");
    sink_fd = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    hdr_fd = atomic_load_explicit(&g_trace_header_fd, memory_order_acquire);
    CHECK(sink_fd >= 0 && hdr_fd >= 0 && sink_fd != hdr_fd);

    n = snprintf(g_test_reuse_path, sizeof(g_test_reuse_path), "%s/reused_hdr_target.txt", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(g_test_reuse_path));
    g_test_reuse_fd = hdr_fd;
    g_test_close_errno = EIO;

    errno = 0;
    close_rc = rewind_close_impl(hdr_fd, fake_ambiguous_close_and_reuse);
    close_err = errno;
    CHECK(close_rc == -1);
    CHECK(close_err == EIO);

    int relocated_hfd = atomic_load_explicit(&g_trace_header_fd, memory_order_acquire);
    CHECK(relocated_hfd >= 0 && relocated_hfd != hdr_fd);
    CHECK(atomic_load_explicit(&g_trace_fd, memory_order_acquire) == sink_fd);
    CHECK(rewind_trace_sink_ready());

    /* Closing sink_fd must mark the trace file INCOMPLETE via relocated_hfd, leaving reused hdr_fd untouched. */
    CHECK(TEST_CLOSE(sink_fd) == 0);
    CHECK(!rewind_trace_sink_ready());
    CHECK(atomic_load_explicit(&g_trace_header_fd, memory_order_acquire) == -1);
    CHECK(trace_file_contains_path(g_trace_file_path, "/tmp/before_hdr_ambig.txt", &hdr_flags));
    CHECK((hdr_flags & REWIND_TRACE_HDR_FLAG_INCOMPLETE) != 0u);

    CHECK(fcntl(hdr_fd, F_GETFD) >= 0);
    CHECK(fstat(hdr_fd, &reused_st) == 0);
    CHECK(reused_st.st_size == 0);
    CHECK(rewind_raw_close(hdr_fd) == 0);
    CHECK(unlink(g_test_reuse_path) == 0);
    CHECK(unlink(g_trace_file_path) == 0);

    /* C. Ambiguous close(hdr_fd) failure without backup header fd (pre-patch fallback) must NOT
     *    pwrite original header flags onto the reused fd and must disable the sink. */
    reset_trace_state_for_test();
    char base_c[4096];
    n = snprintf(base_c, sizeof(base_c), "%s/ambig_hdr_nobackup.rwtr", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(base_c));
    CHECK(setenv(REWIND_TRACE_ENV_FILE, base_c, 1) == 0);

    CHECK(rewind_trace_sink_ready());
    rewind_trace_emit(REWIND_TRACE_OP_OPEN, "/tmp/before_hdr_nobackup.txt");
    hdr_fd = atomic_load_explicit(&g_trace_header_fd, memory_order_acquire);
    CHECK(hdr_fd >= 0);

    n = snprintf(g_test_reuse_path, sizeof(g_test_reuse_path), "%s/reused_hdr_nobackup.txt", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(g_test_reuse_path));
    g_test_reuse_fd = hdr_fd;
    g_test_close_errno = EIO;

    rewind_lock_trace_fd();
    RewindFdGuard guard;
    rewind_init_fd_guard(&guard);
    guard.target_header_fd = hdr_fd;
    CHECK(rewind_prepatch_header_incomplete_fd(
        hdr_fd, &guard.orig_header_flags, &guard.pre_patched_header));
    CHECK(guard.pre_patched_header);
    close_rc = fake_ambiguous_close_and_reuse(hdr_fd);
    CHECK(close_rc == -1);
    rewind_finish_single_fd_op_locked(&guard, close_rc, false);
    rewind_unlock_trace_fd();

    CHECK(atomic_load_explicit(&g_trace_header_fd, memory_order_acquire) == -1);
    CHECK(atomic_load_explicit(&g_trace_fd, memory_order_acquire) == -1);
    CHECK(!rewind_trace_sink_ready());
    CHECK(trace_file_contains_path(g_trace_file_path, "/tmp/before_hdr_nobackup.txt", &hdr_flags));
    CHECK((hdr_flags & REWIND_TRACE_HDR_FLAG_INCOMPLETE) != 0u);

    CHECK(fcntl(hdr_fd, F_GETFD) >= 0);
    CHECK(fstat(hdr_fd, &reused_st) == 0);
    CHECK(reused_st.st_size == 0);
    CHECK(rewind_raw_close(hdr_fd) == 0);
    CHECK(unlink(g_test_reuse_path) == 0);
    CHECK(unlink(g_trace_file_path) == 0);
}

static void test_shm_acquire_slots_exact_full_ring(void) {
    struct {
        RewindTraceRingHeader hdr;
        RewindTraceSlot slots[REWIND_TRACE_MIN_SLOTS];
    } ring;

    /* 1. Single-slot reservation when ring becomes exactly full (cur_head - base == slot_count). */
    memset(&ring, 0, sizeof(ring));
    memcpy(ring.hdr.magic, REWIND_TRACE_MAGIC, REWIND_TRACE_MAGIC_LEN);
    ring.hdr.version = REWIND_TRACE_VERSION;
    ring.hdr.slot_size = REWIND_TRACE_SLOT_SIZE;
    ring.hdr.slot_count = REWIND_TRACE_MIN_SLOTS;
    atomic_store_explicit(&ring.hdr.head, (uint64_t)REWIND_TRACE_MIN_SLOTS,
                          memory_order_relaxed);
    CHECK(rewind_shm_acquire_slots(&ring.hdr, ring.slots,
                                   REWIND_TRACE_MIN_SLOTS - 1u, 0u, 1u));
    CHECK(atomic_load_explicit(&ring.slots[0].flags, memory_order_relaxed) ==
          REWIND_TRACE_FLAG_IN_PROGRESS);

    /* 2. Multi-slot reservation when ring becomes exactly full (cur_head - base == slot_count). */
    memset(&ring, 0, sizeof(ring));
    ring.hdr.slot_count = REWIND_TRACE_MIN_SLOTS;
    atomic_store_explicit(&ring.hdr.head, (uint64_t)REWIND_TRACE_MIN_SLOTS + 2u,
                          memory_order_relaxed);
    CHECK(rewind_shm_acquire_slots(&ring.hdr, ring.slots,
                                   REWIND_TRACE_MIN_SLOTS - 1u, 2u, 3u));
    for (size_t i = 2u; i < 5u; i++) {
        CHECK(atomic_load_explicit(&ring.slots[i].flags, memory_order_relaxed) ==
              REWIND_TRACE_FLAG_IN_PROGRESS);
    }

    /* 3. Over-wrapped reservation (cur_head - base == slot_count + 1) must still fail cleanly. */
    memset(&ring, 0, sizeof(ring));
    ring.hdr.slot_count = REWIND_TRACE_MIN_SLOTS;
    ring.hdr.flags = 0u;
    atomic_store_explicit(&ring.slots[10].flags, 0u, memory_order_relaxed);
    atomic_store_explicit(&ring.hdr.head, (uint64_t)REWIND_TRACE_MIN_SLOTS + 11u,
                          memory_order_relaxed);
    CHECK(!rewind_shm_acquire_slots(&ring.hdr, ring.slots,
                                    REWIND_TRACE_MIN_SLOTS - 1u, 10u, 1u));
    CHECK(atomic_load_explicit(&ring.slots[10].flags, memory_order_relaxed) == 0u);

    /* 4. End-to-end emission filling all 64 slots of an SHM ring must drop 0 events. */
    reset_trace_state_for_test();
    memset(&ring, 0, sizeof(ring));
    memcpy(ring.hdr.magic, REWIND_TRACE_MAGIC, REWIND_TRACE_MAGIC_LEN);
    ring.hdr.version = REWIND_TRACE_VERSION;
    ring.hdr.slot_size = REWIND_TRACE_SLOT_SIZE;
    ring.hdr.slot_count = REWIND_TRACE_MIN_SLOTS;
    g_shm_ring = &ring.hdr;
    g_shm_slot_mask = REWIND_TRACE_MIN_SLOTS - 1u;
    atomic_store_explicit(&g_init_state, 1, memory_order_release);

    for (uint32_t i = 0; i < REWIND_TRACE_MIN_SLOTS; i++) {
        char p[64];
        int pn = snprintf(p, sizeof(p), "/tmp/shm_full_%02u.txt", i);
        CHECK(pn > 0 && (size_t)pn < sizeof(p));
        rewind_trace_emit_resolved(REWIND_TRACE_OP_OPEN, p);
    }
    CHECK(atomic_load_explicit(&ring.hdr.head, memory_order_relaxed) ==
          REWIND_TRACE_MIN_SLOTS);
    CHECK(atomic_load_explicit(&ring.hdr.written, memory_order_relaxed) ==
          REWIND_TRACE_MIN_SLOTS);
    CHECK(atomic_load_explicit(&ring.hdr.dropped, memory_order_relaxed) == 0u);
    g_shm_ring = NULL;
    g_shm_slot_mask = 0u;
}

static size_t trace_file_count_pair(const char *file_path,
                                      uint8_t expected_opcode,
                                      const char *expected_req,
                                      const char *expected_res) {
    int fd = rewind_raw_open(file_path, O_RDONLY, 0);
    CHECK(fd >= 0);

    RewindTraceRingHeader hdr;
    CHECK(rewind_pread_exact(fd, &hdr, sizeof(hdr), 0));
    CHECK(memcmp(hdr.magic, REWIND_TRACE_MAGIC, REWIND_TRACE_MAGIC_LEN) == 0);

    struct stat st;
    CHECK(fstat(fd, &st) == 0);
    CHECK((size_t)st.st_size >= sizeof(hdr));
    size_t total_payload = (size_t)st.st_size - sizeof(hdr);
    CHECK(total_payload % sizeof(RewindTraceSlot) == 0);

    size_t n_slots = total_payload / sizeof(RewindTraceSlot);
    size_t matches = 0u;

    char assembled[4096];
    size_t assembled_len = 0u;
    uint8_t active_op = 0u;
    uint32_t active_pid = 0u;
    uint64_t active_id = 0u;
    bool in_chain = false;

    for (size_t i = 0; i < n_slots; i++) {
        RewindTraceSlot slot;
        CHECK(rewind_pread_exact(fd, &slot, sizeof(slot),
                                 (off_t)(sizeof(hdr) + i * sizeof(slot))));
        if ((slot.flags & REWIND_TRACE_FLAG_COMMITTED) == 0 ||
            (slot.flags & REWIND_TRACE_FLAG_IN_PROGRESS) != 0) {
            continue;
        }
        CHECK(slot.path_len <= REWIND_TRACE_SLOT_PATH_CAP);

        bool has_more = (slot.flags & REWIND_TRACE_FLAG_MORE) != 0;
        if (slot.opcode == REWIND_TRACE_OP_CONT) {
            CHECK(in_chain);
            CHECK(slot.pid == active_pid && slot.event_id == active_id);
            CHECK(assembled_len + slot.path_len <= sizeof(assembled));
            memcpy(assembled + assembled_len, slot.path, slot.path_len);
            assembled_len += slot.path_len;
        } else {
            CHECK(!in_chain);
            active_op = slot.opcode;
            active_pid = slot.pid;
            active_id = slot.event_id;
            assembled_len = slot.path_len;
            memcpy(assembled, slot.path, slot.path_len);
            in_chain = true;
        }

        if (!has_more) {
            in_chain = false;
            if (active_op == expected_opcode) {
                const void *nul = memchr(assembled, '\0', assembled_len);
                size_t req_len = nul != NULL
                                     ? (size_t)((const char *)nul - assembled)
                                     : assembled_len;
                const char *res_ptr = nul != NULL ? ((const char *)nul + 1) : NULL;
                size_t res_len = nul != NULL ? (assembled_len - req_len - 1u) : 0u;

                bool req_ok = strlen(expected_req) == req_len &&
                              memcmp(assembled, expected_req, req_len) == 0;
                bool res_ok = false;
                if (expected_res == NULL) {
                    res_ok = (res_ptr == NULL || res_len == 0u);
                } else {
                    res_ok = (res_ptr != NULL &&
                              strlen(expected_res) == res_len &&
                              memcmp(res_ptr, expected_res, res_len) == 0);
                }
                if (req_ok && res_ok) {
                    matches++;
                }
            }
        }
    }
    CHECK(!in_chain);
    (void)rewind_raw_close(fd);
    return matches;
}

static void test_symlink_resolution_and_dedup_on_repoint(const char *tmp_dir) {
    /* U-GBN-04: capture access-time resolved path in trace records & dedup key. */
    reset_trace_state_for_test();
    char trace_base[4096];
    int n = snprintf(trace_base, sizeof(trace_base), "%s/sym_trace.rwtr", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(trace_base));
    CHECK(setenv(REWIND_TRACE_ENV_FILE, trace_base, 1) == 0);
    unsetenv(REWIND_TRACE_ENV_SHM);

    char hidden_dir[4608];
    char hidden_sub[4608];
    char other_dir[4608];
    CHECK(snprintf(hidden_dir, sizeof(hidden_dir), "%s/hidden", tmp_dir) > 0);
    CHECK(snprintf(hidden_sub, sizeof(hidden_sub), "%s/hidden/sub", tmp_dir) > 0);
    CHECK(snprintf(other_dir, sizeof(other_dir), "%s/other", tmp_dir) > 0);
    CHECK(mkdir(hidden_dir, 0755) == 0);
    CHECK(mkdir(hidden_sub, 0755) == 0);
    CHECK(mkdir(other_dir, 0755) == 0);

    char secret_file[4608];
    char declared_file[4608];
    char hidden_trav_target[4608];
    CHECK(snprintf(secret_file, sizeof(secret_file), "%s/secret.txt", tmp_dir) > 0);
    CHECK(snprintf(declared_file, sizeof(declared_file), "%s/declared.txt", tmp_dir) > 0);
    CHECK(snprintf(hidden_trav_target, sizeof(hidden_trav_target), "%s/hidden/data.txt", tmp_dir) > 0);

    int wfd = rewind_raw_open(secret_file, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(wfd >= 0);
    CHECK(rewind_raw_close(wfd) == 0);
    wfd = rewind_raw_open(declared_file, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(wfd >= 0);
    CHECK(rewind_raw_close(wfd) == 0);
    wfd = rewind_raw_open(hidden_trav_target, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(wfd >= 0);
    CHECK(rewind_raw_close(wfd) == 0);

    char canon_tmp[4096];
    char canon_secret[4096];
    char canon_declared[4096];
    char canon_hidden_data[4096];
    CHECK(realpath(tmp_dir, canon_tmp) != NULL);
    CHECK(realpath(secret_file, canon_secret) != NULL);
    CHECK(realpath(declared_file, canon_declared) != NULL);
    CHECK(realpath(hidden_trav_target, canon_hidden_data) != NULL);

    char link_file[4608];
    CHECK(snprintf(link_file, sizeof(link_file), "%s/active_link.txt", tmp_dir) > 0);
    CHECK(symlink(secret_file, link_file) == 0);

    char dir_link[4608];
    CHECK(snprintf(dir_link, sizeof(dir_link), "%s/other/link", tmp_dir) > 0);
    CHECK(symlink(hidden_sub, dir_link) == 0);

    CHECK(rewind_trace_sink_ready());

    /* 1. Open through link -> secret.txt, then repoint link -> declared.txt and open again.
     *    Dedup must hash both requested and resolved target so both distinct accesses are recorded. */
    int rfd1 = TEST_OPEN(link_file, O_RDONLY);
    CHECK(rfd1 >= 0);
    CHECK(rewind_raw_close(rfd1) == 0);

    CHECK(unlink(link_file) == 0);
    CHECK(symlink(declared_file, link_file) == 0);

    int rfd2 = TEST_OPEN(link_file, O_RDONLY);
    CHECK(rfd2 >= 0);
    CHECK(rewind_raw_close(rfd2) == 0);

    /* Identical access repeated must still be deduplicated. */
    int rfd3 = TEST_OPEN(link_file, O_RDONLY);
    CHECK(rfd3 >= 0);
    CHECK(rewind_raw_close(rfd3) == 0);

    /* 2. openat with fd & stat on link/../data.txt through dir_link -> hidden/sub. */
    int od = rewind_raw_open(tmp_dir, O_RDONLY, 0);
    CHECK(od >= 0);
    int at_fd = TEST_OPENAT(od, "other/link/../data.txt", O_RDONLY);
    CHECK(at_fd >= 0);
    CHECK(rewind_raw_close(at_fd) == 0);
    CHECK(rewind_raw_close(od) == 0);

    char trav_path[4608];
    CHECK(snprintf(trav_path, sizeof(trav_path), "%s/other/link/../data.txt", tmp_dir) > 0);
    struct stat st;
    CHECK(TEST_STAT(trav_path, &st) == 0);

    /* 3. lstat must NOT follow the final symlink component (resolved preserves link name under canon_tmp). */
    char canon_link[4608];
    CHECK(snprintf(canon_link, sizeof(canon_link), "%s/active_link.txt", canon_tmp) > 0);
    CHECK(TEST_LSTAT(link_file, &st) == 0);

    /* Verify emitted trace records before cleaning up files. */
    CHECK(trace_file_count_pair(g_trace_file_path, REWIND_TRACE_OP_OPEN, link_file, canon_secret) == 1u);
    CHECK(trace_file_count_pair(g_trace_file_path, REWIND_TRACE_OP_OPEN, link_file, canon_declared) == 1u);

    char expected_at_req[4608];
    CHECK(snprintf(expected_at_req, sizeof(expected_at_req), "%s/other/link/../data.txt", canon_tmp) > 0);
    /* note: F_GETPATH on od returns canon_tmp (on macOS) or /tmp (on Linux), matching realpath(tmp_dir)/raw tmp_dir */
    size_t at_canon = trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN, expected_at_req, canon_hidden_data);
    size_t at_raw = trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN, trav_path, canon_hidden_data);
    CHECK(at_canon + at_raw == 1u);

    CHECK(trace_file_count_pair(g_trace_file_path, REWIND_TRACE_OP_STAT, trav_path, canon_hidden_data) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, link_file, canon_link) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, link_file, canon_declared) == 0u);

    /* V-GBN-05: Ordinary file accessed via canonical path (requested == resolved)
     * must still emit requested\0resolved so replacing it with a symlink later
     * cannot hide its access-time identity. */
    char ordinary_file[4608];
    char ordinary_lstat_file[4608];
    CHECK(snprintf(ordinary_file, sizeof(ordinary_file), "%s/ordinary.txt", canon_tmp) > 0);
    CHECK(snprintf(ordinary_lstat_file, sizeof(ordinary_lstat_file), "%s/ordinary_lstat.txt", canon_tmp) > 0);
    wfd = rewind_raw_open(ordinary_file, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(wfd >= 0);
    CHECK(rewind_raw_close(wfd) == 0);
    wfd = rewind_raw_open(ordinary_lstat_file, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(wfd >= 0);
    CHECK(rewind_raw_close(wfd) == 0);

    int ord_fd = TEST_OPEN(ordinary_file, O_RDONLY);
    CHECK(ord_fd >= 0);
    CHECK(rewind_raw_close(ord_fd) == 0);
    CHECK(TEST_STAT(ordinary_file, &st) == 0);
    CHECK(TEST_LSTAT(ordinary_lstat_file, &st) == 0);

    CHECK(unlink(ordinary_file) == 0);
    CHECK(symlink(declared_file, ordinary_file) == 0);

    int ord_fd_after = TEST_OPEN(ordinary_file, O_RDONLY);
    CHECK(ord_fd_after >= 0);
    CHECK(rewind_raw_close(ord_fd_after) == 0);

    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN, ordinary_file, ordinary_file) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN, ordinary_file, canon_declared) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, ordinary_file, ordinary_file) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, ordinary_lstat_file, ordinary_lstat_file) == 1u);

    int sink_fd = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    CHECK(TEST_CLOSE(sink_fd) == 0);

    CHECK(unlink(g_trace_file_path) == 0);
    CHECK(unlink(ordinary_lstat_file) == 0);
    CHECK(unlink(ordinary_file) == 0);
    CHECK(unlink(dir_link) == 0);
    CHECK(unlink(link_file) == 0);
    CHECK(unlink(hidden_trav_target) == 0);
    CHECK(unlink(declared_file) == 0);
    CHECK(unlink(secret_file) == 0);
    CHECK(rmdir(hidden_sub) == 0);
    CHECK(rmdir(hidden_dir) == 0);
    CHECK(rmdir(other_dir) == 0);
}

static void test_lstat_trailing_slash_follows_directory_symlink(const char *tmp_dir) {
    /* AB-GBN-05: trailing '/' in lstat() follows directory symlinks (e.g. /tmp/ -> /private/tmp). */
    reset_trace_state_for_test();
    char trace_base[4096];
    int n = snprintf(trace_base, sizeof(trace_base), "%s/lstat_slash.rwtr", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(trace_base));
    CHECK(setenv(REWIND_TRACE_ENV_FILE, trace_base, 1) == 0);
    unsetenv(REWIND_TRACE_ENV_SHM);

    char target_dir[4608];
    char dir_link[4608];
    char dir_link_slash[4608];
    char dir_link_multi_slash[4608];
    CHECK(snprintf(target_dir, sizeof(target_dir), "%s/ab05_target_dir", tmp_dir) > 0);
    CHECK(snprintf(dir_link, sizeof(dir_link), "%s/ab05_dir_link", tmp_dir) > 0);
    CHECK(snprintf(dir_link_slash, sizeof(dir_link_slash), "%s/ab05_dir_link/", tmp_dir) > 0);
    CHECK(snprintf(dir_link_multi_slash, sizeof(dir_link_multi_slash), "%s/ab05_dir_link///", tmp_dir) > 0);
    CHECK(mkdir(target_dir, 0755) == 0);
    CHECK(symlink(target_dir, dir_link) == 0);

    char canon_tmp[4096];
    char canon_target[4096];
    char canon_link_nofol[4608];
    CHECK(realpath(tmp_dir, canon_tmp) != NULL);
    CHECK(realpath(target_dir, canon_target) != NULL);
    CHECK(snprintf(canon_link_nofol, sizeof(canon_link_nofol), "%s/ab05_dir_link", canon_tmp) > 0);

    CHECK(rewind_trace_sink_ready());

    struct stat st;
    CHECK(TEST_LSTAT(dir_link, &st) == 0);
    CHECK(S_ISLNK(st.st_mode));

    CHECK(TEST_LSTAT(dir_link_slash, &st) == 0);
    CHECK(S_ISDIR(st.st_mode));

    CHECK(TEST_LSTAT(dir_link_multi_slash, &st) == 0);
    CHECK(S_ISDIR(st.st_mode));

    /* Also exercise relative lstat with and without trailing '/'. */
    char orig_cwd[4096];
    CHECK(getcwd(orig_cwd, sizeof(orig_cwd)) != NULL);
    CHECK(chdir(tmp_dir) == 0);
    CHECK(TEST_LSTAT("ab05_dir_link", &st) == 0);
    CHECK(S_ISLNK(st.st_mode));
    CHECK(TEST_LSTAT("ab05_dir_link/", &st) == 0);
    CHECK(S_ISDIR(st.st_mode));
    CHECK(chdir(orig_cwd) == 0);

    /* Also verify /tmp/ vs /tmp when /tmp is a symlink (e.g. /tmp -> private/tmp on macOS). */
    struct stat tmp_link_st;
    char canon_system_tmp[4096];
    if (lstat("/tmp", &tmp_link_st) == 0 && S_ISLNK(tmp_link_st.st_mode) &&
        realpath("/tmp", canon_system_tmp) != NULL) {
        CHECK(TEST_LSTAT("/tmp", &st) == 0);
        CHECK(TEST_LSTAT("/tmp/", &st) == 0);
        CHECK(trace_file_count_pair(
            g_trace_file_path, REWIND_TRACE_OP_STAT, "/tmp", "/tmp") == 1u);
        CHECK(trace_file_count_pair(
            g_trace_file_path, REWIND_TRACE_OP_STAT, "/tmp/", canon_system_tmp) == 1u);
    }

    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, dir_link, canon_link_nofol) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, dir_link_slash, canon_target) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, dir_link_multi_slash, canon_target) == 1u);

    char rel_slash_req[4608];
    CHECK(snprintf(rel_slash_req, sizeof(rel_slash_req), "%s/ab05_dir_link/", canon_tmp) > 0);
    size_t rel_canon = trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, rel_slash_req, canon_target);
    size_t rel_raw = trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, dir_link_slash, canon_target);
    /* Dedup may coalesce if dir_link_slash == rel_slash_req, or record distinct requested strings. */
    CHECK(rel_canon + rel_raw >= 1u);

    int sink_fd = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    CHECK(TEST_CLOSE(sink_fd) == 0);
    CHECK(unlink(g_trace_file_path) == 0);
    CHECK(unlink(dir_link) == 0);
    CHECK(rmdir(target_dir) == 0);
}

static void test_relative_trace_dest_across_fork_and_chdir(const char *tmp_dir) {
    /* X-GBN-06: relative REWIND_TRACE_FILE must be absolutized/cached so forked
     * children that chdir() still write into the original trace destination. */
    char orig_cwd[4096];
    CHECK(getcwd(orig_cwd, sizeof(orig_cwd)) != NULL);

    char work_root[4096];
    CHECK(snprintf(work_root, sizeof(work_root), "%s/xgbn06_rel", tmp_dir) > 0);
    CHECK(mkdir(work_root, 0755) == 0);

    char trace_dir[4096];
    CHECK(snprintf(trace_dir, sizeof(trace_dir), "%s/traces", work_root) > 0);
    CHECK(mkdir(trace_dir, 0755) == 0);

    char other_cwd[4096];
    CHECK(snprintf(other_cwd, sizeof(other_cwd), "%s/other_cwd", work_root) > 0);
    CHECK(mkdir(other_cwd, 0755) == 0);

    /* Case 1: relative trace directory ("./traces"). */
    reset_trace_state_for_test();
    CHECK(chdir(work_root) == 0);
    CHECK(setenv(REWIND_TRACE_ENV_FILE, "./traces", 1) == 0);
    unsetenv(REWIND_TRACE_ENV_SHM);

    CHECK(rewind_trace_sink_ready());
    const char *updated_env = getenv(REWIND_TRACE_ENV_FILE);
    CHECK(updated_env != NULL && updated_env[0] == '/');

    int parent_sink = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    CHECK(parent_sink >= 0);

    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        if (chdir(other_cwd) != 0) {
            _exit(10);
        }
        if (!rewind_trace_sink_ready()) {
            _exit(11);
        }
        rewind_trace_emit(REWIND_TRACE_OP_OPEN, "/tmp/xgbn06_child_dir_read.txt");
        int child_sink = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
        if (child_sink < 0 || TEST_CLOSE(child_sink) != 0) {
            _exit(12);
        }
        _exit(0);
    }

    int status = 0;
    CHECK(waitpid(child, &status, 0) == child);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(TEST_CLOSE(parent_sink) == 0);

    char child_trace_file[4096];
    CHECK(snprintf(child_trace_file, sizeof(child_trace_file),
                   "%s/rewind-trace.%u.bin", trace_dir, (unsigned)child) > 0);
    uint32_t child_flags = 0u;
    CHECK(trace_file_contains_path(child_trace_file,
                                   "/tmp/xgbn06_child_dir_read.txt",
                                   &child_flags));
    CHECK(unlink(child_trace_file) == 0);
    CHECK(unlink(g_trace_file_path) == 0);

    /* Case 2: relative trace file base ("traces/sub_base.rwtr") + chdir before child emit. */
    reset_trace_state_for_test();
    CHECK(chdir(work_root) == 0);
    CHECK(setenv(REWIND_TRACE_ENV_FILE, "traces/sub_base.rwtr", 1) == 0);
    CHECK(rewind_trace_sink_ready());
    updated_env = getenv(REWIND_TRACE_ENV_FILE);
    CHECK(updated_env != NULL && updated_env[0] == '/');

    parent_sink = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    CHECK(parent_sink >= 0);

    pid_t child2 = fork();
    CHECK(child2 >= 0);
    if (child2 == 0) {
        if (chdir(other_cwd) != 0) {
            _exit(20);
        }
        if (!rewind_trace_sink_ready()) {
            _exit(21);
        }
        rewind_trace_emit(REWIND_TRACE_OP_OPEN, "/tmp/xgbn06_child_base_read.txt");
        int child_sink = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
        if (child_sink < 0 || TEST_CLOSE(child_sink) != 0) {
            _exit(22);
        }
        _exit(0);
    }

    status = 0;
    CHECK(waitpid(child2, &status, 0) == child2);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(TEST_CLOSE(parent_sink) == 0);

    char child2_trace_file[4096];
    CHECK(snprintf(child2_trace_file, sizeof(child2_trace_file),
                   "%s/sub_base.rwtr.%u", trace_dir, (unsigned)child2) > 0);
    CHECK(trace_file_contains_path(child2_trace_file,
                                   "/tmp/xgbn06_child_base_read.txt",
                                   &child_flags));
    CHECK(unlink(child2_trace_file) == 0);
    CHECK(unlink(g_trace_file_path) == 0);

    CHECK(chdir(orig_cwd) == 0);
    CHECK(rmdir(other_cwd) == 0);
    CHECK(rmdir(trace_dir) == 0);
    CHECK(rmdir(work_root) == 0);
}

static void test_rename_destination_canonicalizes_parent_when_leaf_missing(const char *tmp_dir) {
    /* AC-GBN-06: rename destinations (no-follow) canonicalize the existing parent
     * directory and append the literal final component even when the leaf does
     * not exist yet and the path contains no '..'. */
    reset_trace_state_for_test();
    char trace_base[4096];
    int n = snprintf(trace_base, sizeof(trace_base), "%s/rename_dest.rwtr", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(trace_base));
    CHECK(setenv(REWIND_TRACE_ENV_FILE, trace_base, 1) == 0);
    unsetenv(REWIND_TRACE_ENV_SHM);

    char real_dir[4608];
    char dir_link[4608];
    CHECK(snprintf(real_dir, sizeof(real_dir), "%s/ac06_real_dir", tmp_dir) > 0);
    CHECK(snprintf(dir_link, sizeof(dir_link), "%s/ac06_link", tmp_dir) > 0);
    CHECK(mkdir(real_dir, 0755) == 0);
    CHECK(symlink(real_dir, dir_link) == 0);

    char canon_real[4096];
    CHECK(realpath(real_dir, canon_real) != NULL);

    char src_abs[4608];
    char dest_abs_req[4608];
    char dest_abs_canon[4608];
    CHECK(snprintf(src_abs, sizeof(src_abs), "%s/src_abs.txt", dir_link) > 0);
    CHECK(snprintf(dest_abs_req, sizeof(dest_abs_req), "%s/dest_abs_new.txt", dir_link) > 0);
    CHECK(snprintf(dest_abs_canon, sizeof(dest_abs_canon), "%s/dest_abs_new.txt", canon_real) > 0);

    int wfd = rewind_raw_open(src_abs, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(wfd >= 0);
    CHECK(rewind_raw_close(wfd) == 0);

    char src_rel_full[4608];
    CHECK(snprintf(src_rel_full, sizeof(src_rel_full), "%s/rel_src.txt", dir_link) > 0);
    wfd = rewind_raw_open(src_rel_full, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(wfd >= 0);
    CHECK(rewind_raw_close(wfd) == 0);

    char src_at_full[4608];
    CHECK(snprintf(src_at_full, sizeof(src_at_full), "%s/at_src.txt", dir_link) > 0);
    wfd = rewind_raw_open(src_at_full, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(wfd >= 0);
    CHECK(rewind_raw_close(wfd) == 0);

    char other_target[4608];
    char canon_other_target[4096];
    char existing_sym_leaf[4608];
    char over_src[4608];
    char expected_sym_canon[4608];
    CHECK(snprintf(other_target, sizeof(other_target), "%s/ac06_other.txt", tmp_dir) > 0);
    wfd = rewind_raw_open(other_target, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(wfd >= 0);
    CHECK(rewind_raw_close(wfd) == 0);
    CHECK(realpath(other_target, canon_other_target) != NULL);

    CHECK(snprintf(existing_sym_leaf, sizeof(existing_sym_leaf), "%s/sym_leaf.txt", dir_link) > 0);
    CHECK(symlink(other_target, existing_sym_leaf) == 0);
    CHECK(snprintf(expected_sym_canon, sizeof(expected_sym_canon), "%s/sym_leaf.txt", canon_real) > 0);

    CHECK(snprintf(over_src, sizeof(over_src), "%s/over_src.txt", dir_link) > 0);
    wfd = rewind_raw_open(over_src, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(wfd >= 0);
    CHECK(rewind_raw_close(wfd) == 0);

    CHECK(rewind_trace_sink_ready());

    /* 1. Absolute rename to non-existent leaf under symlink parent (no '..'). */
    CHECK(TEST_RENAME(src_abs, dest_abs_req) == 0);

    /* 2. Relative rename to non-existent leaf under symlink parent (no '..'). */
    char orig_cwd[4096];
    CHECK(getcwd(orig_cwd, sizeof(orig_cwd)) != NULL);
    CHECK(chdir(tmp_dir) == 0);
    char cur_cwd[4096];
    CHECK(getcwd(cur_cwd, sizeof(cur_cwd)) != NULL);
    char dest_rel_req[4608];
    char dest_rel_canon[4608];
    CHECK(snprintf(dest_rel_req, sizeof(dest_rel_req), "%s/ac06_link/rel_dest_new.txt", cur_cwd) > 0);
    CHECK(snprintf(dest_rel_canon, sizeof(dest_rel_canon), "%s/rel_dest_new.txt", canon_real) > 0);
    CHECK(TEST_RENAME("ac06_link/rel_src.txt", "ac06_link/rel_dest_new.txt") == 0);
    CHECK(chdir(orig_cwd) == 0);

    /* 3. renameat to non-existent leaf under dirfd opened on symlink parent (no '..'). */
    int dfd = rewind_raw_open(dir_link, O_RDONLY, 0);
    CHECK(dfd >= 0);
    CHECK(TEST_RENAMEAT(dfd, "at_src.txt", dfd, "at_dest_new.txt") == 0);
    CHECK(rewind_raw_close(dfd) == 0);

    /* 4. Rename onto existing symlink leaf must still preserve leaf (no-follow). */
    CHECK(TEST_RENAME(over_src, existing_sym_leaf) == 0);

    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_RENAME, dest_abs_req, dest_abs_canon) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_RENAME, dest_rel_req, dest_rel_canon) == 1u);

    char at_req_canon[4608];
    char at_req_raw[4608];
    CHECK(snprintf(at_req_canon, sizeof(at_req_canon), "%s/at_dest_new.txt", canon_real) > 0);
    CHECK(snprintf(at_req_raw, sizeof(at_req_raw), "%s/at_dest_new.txt", dir_link) > 0);
    size_t at_c = trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_RENAME, at_req_canon, at_req_canon);
    size_t at_r = trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_RENAME, at_req_raw, at_req_canon);
    CHECK(at_c + at_r == 1u);

    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_RENAME, existing_sym_leaf, expected_sym_canon) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_RENAME, existing_sym_leaf, canon_other_target) == 0u);

    int sink_fd = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    CHECK(TEST_CLOSE(sink_fd) == 0);

    CHECK(unlink(g_trace_file_path) == 0);
    CHECK(unlink(dest_abs_canon) == 0);
    CHECK(unlink(dest_rel_canon) == 0);
    CHECK(unlink(at_req_canon) == 0);
    CHECK(unlink(expected_sym_canon) == 0);
    CHECK(unlink(other_target) == 0);
    CHECK(unlink(dir_link) == 0);
    CHECK(rmdir(real_dir) == 0);
}

static void test_following_missing_leaf_and_dangling_symlink_resolution(const char *tmp_dir) {
    /* AD-GBN-05: Following ops on missing final component canonicalize the existing parent
     * at trace time, while dangling symlinks and unresolvable intermediate parents are marked
     * unresolved instead of silently collapsing to parent/leaf. */
    reset_trace_state_for_test();
    char trace_base[4096];
    int n = snprintf(trace_base, sizeof(trace_base), "%s/ad05_trace.rwtr", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(trace_base));
    CHECK(setenv(REWIND_TRACE_ENV_FILE, trace_base, 1) == 0);
    unsetenv(REWIND_TRACE_ENV_SHM);

    char real_dir[4608];
    char other_dir[4608];
    char dir_link[4608];
    char dangling_link[4608];
    char dangling_target[4608];
    char dangling_parent_link[4608];
    CHECK(snprintf(real_dir, sizeof(real_dir), "%s/ad05_real", tmp_dir) > 0);
    CHECK(snprintf(other_dir, sizeof(other_dir), "%s/ad05_other", tmp_dir) > 0);
    CHECK(snprintf(dir_link, sizeof(dir_link), "%s/ad05_link", tmp_dir) > 0);
    CHECK(snprintf(dangling_link, sizeof(dangling_link), "%s/ad05_dangling", real_dir) > 0);
    CHECK(snprintf(dangling_target, sizeof(dangling_target), "%s/ad05_nowhere/secret.txt", tmp_dir) > 0);
    CHECK(snprintf(dangling_parent_link, sizeof(dangling_parent_link), "%s/ad05_dangling_dir", tmp_dir) > 0);
    CHECK(mkdir(real_dir, 0755) == 0);
    CHECK(mkdir(other_dir, 0755) == 0);
    CHECK(symlink(real_dir, dir_link) == 0);
    CHECK(symlink(dangling_target, dangling_link) == 0);
    CHECK(symlink(dangling_target, dangling_parent_link) == 0);

    char canon_real[4096];
    char canon_other[4096];
    CHECK(realpath(real_dir, canon_real) != NULL);
    CHECK(realpath(other_dir, canon_other) != NULL);

    CHECK(rewind_trace_sink_ready());

    /* 1. stat() / open() / openat() on missing leaf under symlink parent (no '..'). */
    char stat_missing_req[4608];
    char stat_missing_res[4608];
    CHECK(snprintf(stat_missing_req, sizeof(stat_missing_req), "%s/missing_stat.txt", dir_link) > 0);
    CHECK(snprintf(stat_missing_res, sizeof(stat_missing_res), "%s/missing_stat.txt", canon_real) > 0);
    struct stat st;
    errno = 0;
    CHECK(TEST_STAT(stat_missing_req, &st) == -1 && errno == ENOENT);

    char open_missing_req[4608];
    char open_missing_res[4608];
    CHECK(snprintf(open_missing_req, sizeof(open_missing_req), "%s/missing_open.txt", dir_link) > 0);
    CHECK(snprintf(open_missing_res, sizeof(open_missing_res), "%s/missing_open.txt", canon_real) > 0);
    errno = 0;
    CHECK(TEST_OPEN(open_missing_req, O_RDONLY) == -1 && errno == ENOENT);

    int dfd = rewind_raw_open(dir_link, O_RDONLY, 0);
    CHECK(dfd >= 0);
    errno = 0;
    CHECK(TEST_OPENAT(dfd, "missing_at.txt", O_RDONLY) == -1 && errno == ENOENT);
    CHECK(rewind_raw_close(dfd) == 0);

    /* Repoint dir_link -> other_dir and stat missing_stat.txt again: trace must keep BOTH
     * access-time canonical parents distinct and never conflate them. */
    CHECK(unlink(dir_link) == 0);
    CHECK(symlink(other_dir, dir_link) == 0);
    char stat_missing_other_res[4608];
    CHECK(snprintf(stat_missing_other_res, sizeof(stat_missing_other_res), "%s/missing_stat.txt", canon_other) > 0);
    errno = 0;
    CHECK(TEST_STAT(stat_missing_req, &st) == -1 && errno == ENOENT);

    /* 2. Dangling symlink on following ops (both direct and via '..') must preserve dangling handling
     *    and emit <unresolved-symlink> instead of canon_real/ad05_dangling. */
    char dangling_via_dotdot[4608];
    CHECK(snprintf(dangling_via_dotdot, sizeof(dangling_via_dotdot), "%s/../ad05_real/ad05_dangling", real_dir) > 0);
    char bogus_dangling_join[4608];
    CHECK(snprintf(bogus_dangling_join, sizeof(bogus_dangling_join), "%s/ad05_dangling", canon_real) > 0);
    errno = 0;
    CHECK(TEST_STAT(dangling_link, &st) == -1 && errno == ENOENT);
    errno = 0;
    CHECK(TEST_STAT(dangling_via_dotdot, &st) == -1 && errno == ENOENT);
    errno = 0;
    CHECK(TEST_OPEN(dangling_link, O_RDONLY) == -1 && errno == ENOENT);

    /* Non-following lstat(dangling_link) still resolves the link entry inside canon_real,
     * while trailing '/' forces follow and produces <unresolved-symlink>. */
    char dangling_slash[4608];
    CHECK(snprintf(dangling_slash, sizeof(dangling_slash), "%s/", dangling_link) > 0);
    CHECK(TEST_LSTAT(dangling_link, &st) == 0 && S_ISLNK(st.st_mode));
    errno = 0;
    CHECK(TEST_LSTAT(dangling_slash, &st) == -1 && errno == ENOENT);

    /* 3. Missing/dangling intermediate parents emit <unresolved-realpath>. */
    char missing_parent_req[4608];
    char dangling_parent_child_req[4608];
    CHECK(snprintf(missing_parent_req, sizeof(missing_parent_req), "%s/missing_sub/file.txt", tmp_dir) > 0);
    CHECK(snprintf(dangling_parent_child_req, sizeof(dangling_parent_child_req), "%s/child.txt", dangling_parent_link) > 0);
    errno = 0;
    CHECK(TEST_STAT(missing_parent_req, &st) == -1 && errno == ENOENT);
    errno = 0;
    CHECK(TEST_OPEN(dangling_parent_child_req, O_RDONLY) == -1 && errno == ENOENT);

    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, stat_missing_req, stat_missing_res) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, stat_missing_req, stat_missing_other_res) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN, open_missing_req, open_missing_res) == 1u);

    char at_req_canon[4608];
    char at_req_raw[4608];
    char at_res[4608];
    CHECK(snprintf(at_req_canon, sizeof(at_req_canon), "%s/missing_at.txt", canon_real) > 0);
    CHECK(snprintf(at_req_raw, sizeof(at_req_raw), "%s/missing_at.txt", dir_link) > 0);
    CHECK(snprintf(at_res, sizeof(at_res), "%s/missing_at.txt", canon_real) > 0);
    CHECK(trace_file_count_pair(g_trace_file_path, REWIND_TRACE_OP_OPEN, at_req_canon, at_res) +
              trace_file_count_pair(g_trace_file_path, REWIND_TRACE_OP_OPEN, at_req_raw, at_res) ==
          1u);

    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, dangling_link, "<unresolved-symlink>") == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, dangling_via_dotdot, "<unresolved-symlink>") == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN, dangling_link, "<unresolved-symlink>") == 1u);
    /* Non-following lstat(dangling_link) resolves to canon_real/ad05_dangling once; following ops must not. */
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, dangling_link, bogus_dangling_join) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, dangling_via_dotdot, bogus_dangling_join) == 0u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, dangling_slash, "<unresolved-symlink>") == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_STAT, missing_parent_req, "<unresolved-realpath>") == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN, dangling_parent_child_req, "<unresolved-realpath>") == 1u);

    int sink_fd = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    CHECK(TEST_CLOSE(sink_fd) == 0);

    CHECK(unlink(g_trace_file_path) == 0);
    CHECK(unlink(dangling_parent_link) == 0);
    CHECK(unlink(dangling_link) == 0);
    CHECK(unlink(dir_link) == 0);
    CHECK(rmdir(other_dir) == 0);
    CHECK(rmdir(real_dir) == 0);
}

static void test_open_excl_and_fopen_x_do_not_follow_symlinks(const char *tmp_dir) {
    /* AE-GBN-05: O_CREAT|O_EXCL and fopen(..., "...x") do not follow final-component
     * symlinks on failure, resolving to canonical_parent/leaf instead of the target
     * or <unresolved-symlink>. */
    reset_trace_state_for_test();
    char trace_base[4096];
    int n = snprintf(trace_base, sizeof(trace_base), "%s/ae05_trace.rwtr", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(trace_base));
    CHECK(setenv(REWIND_TRACE_ENV_FILE, trace_base, 1) == 0);
    unsetenv(REWIND_TRACE_ENV_SHM);

    char real_dir[4608];
    char dir_link[4608];
    char secret_dir[4608];
    char secret_target[4608];
    char existing_sym[4608];
    char dangling_sym[4608];
    char new_excl_req[4608];
    CHECK(snprintf(real_dir, sizeof(real_dir), "%s/ae05_real", tmp_dir) > 0);
    CHECK(snprintf(dir_link, sizeof(dir_link), "%s/ae05_link", tmp_dir) > 0);
    CHECK(snprintf(secret_dir, sizeof(secret_dir), "%s/ae05_secret", tmp_dir) > 0);
    CHECK(snprintf(secret_target, sizeof(secret_target), "%s/secret.txt", secret_dir) > 0);
    CHECK(snprintf(existing_sym, sizeof(existing_sym), "%s/existing_sym", dir_link) > 0);
    CHECK(snprintf(dangling_sym, sizeof(dangling_sym), "%s/dangling_sym", dir_link) > 0);
    CHECK(snprintf(new_excl_req, sizeof(new_excl_req), "%s/new_excl.txt", dir_link) > 0);
    CHECK(mkdir(real_dir, 0755) == 0);
    CHECK(mkdir(secret_dir, 0755) == 0);
    CHECK(symlink(real_dir, dir_link) == 0);

    int sfd = rewind_raw_open(secret_target, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(sfd >= 0);
    CHECK(rewind_raw_close(sfd) == 0);

    CHECK(symlink(secret_target, existing_sym) == 0);
    char missing_target[4608];
    CHECK(snprintf(missing_target, sizeof(missing_target), "%s/missing.txt", secret_dir) > 0);
    CHECK(symlink(missing_target, dangling_sym) == 0);

    char canon_real[4096];
    char canon_secret[4096];
    CHECK(realpath(real_dir, canon_real) != NULL);
    CHECK(realpath(secret_target, canon_secret) != NULL);

    char expected_existing_res[4608];
    char expected_dangling_res[4608];
    char expected_new_res[4608];
    CHECK(snprintf(expected_existing_res, sizeof(expected_existing_res), "%s/existing_sym", canon_real) > 0);
    CHECK(snprintf(expected_dangling_res, sizeof(expected_dangling_res), "%s/dangling_sym", canon_real) > 0);
    CHECK(snprintf(expected_new_res, sizeof(expected_new_res), "%s/new_excl.txt", canon_real) > 0);

    CHECK(rewind_trace_sink_ready());

    /* 1. open / openat with O_CREAT | O_EXCL must fail with EEXIST and resolve non-following. */
    errno = 0;
    CHECK(TEST_OPEN_MODE(existing_sym, O_RDWR | O_CREAT | O_EXCL, 0644) == -1 && errno == EEXIST);
    errno = 0;
    CHECK(TEST_OPEN_MODE(dangling_sym, O_RDONLY | O_CREAT | O_EXCL, 0644) == -1 && errno == EEXIST);

    int dfd = rewind_raw_open(dir_link, O_RDONLY, 0);
    CHECK(dfd >= 0);
    errno = 0;
    CHECK(TEST_OPENAT_MODE(dfd, "existing_sym", O_RDWR | O_CREAT | O_EXCL, 0644) == -1 && errno == EEXIST);
    CHECK(rewind_raw_close(dfd) == 0);

    /* 2. fopen(..., "w+x") and "wx" on existing/dangling symlinks fail with EEXIST and resolve non-following. */
    errno = 0;
    CHECK(TEST_FOPEN(existing_sym, "w+x") == NULL && errno == EEXIST);
    errno = 0;
    CHECK(TEST_FOPEN(dangling_sym, "w+x") == NULL && errno == EEXIST);
    errno = 0;
    CHECK(TEST_FOPEN(existing_sym, "wx") == NULL && errno == EEXIST);

    /* 3. fopen(..., "w+x") on nonexistent leaf succeeds and resolves to canonical real path. */
    FILE *new_fp = TEST_FOPEN(new_excl_req, "w+x");
    CHECK(new_fp != NULL);
    CHECK(fclose(new_fp) == 0);

    /* 4. O_CREAT without O_EXCL continues to follow existing symlinks. */
    int follow_fd = TEST_OPEN_MODE(existing_sym, O_RDONLY | O_CREAT, 0644);
    CHECK(follow_fd >= 0);
    CHECK(TEST_CLOSE(follow_fd) == 0);

    /* Assert trace records for non-following O_CREAT|O_EXCL and fopen("...x"). */
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN_RDWR, existing_sym, expected_existing_res) >= 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN_RDWR, existing_sym, canon_secret) == 0u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN_WRITE, existing_sym, expected_existing_res) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN_WRITE, existing_sym, canon_secret) == 0u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN, dangling_sym, expected_dangling_res) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN, dangling_sym, "<unresolved-symlink>") == 0u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN_RDWR, dangling_sym, expected_dangling_res) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN_RDWR, dangling_sym, "<unresolved-symlink>") == 0u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN_RDWR, new_excl_req, expected_new_res) == 1u);
    CHECK(trace_file_count_pair(
        g_trace_file_path, REWIND_TRACE_OP_OPEN, existing_sym, canon_secret) == 1u);

    int sink_fd = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    CHECK(TEST_CLOSE(sink_fd) == 0);

    CHECK(unlink(g_trace_file_path) == 0);
    CHECK(unlink(expected_new_res) == 0);
    CHECK(unlink(existing_sym) == 0);
    CHECK(unlink(dangling_sym) == 0);
    CHECK(unlink(dir_link) == 0);
    CHECK(unlink(secret_target) == 0);
    CHECK(rmdir(secret_dir) == 0);
    CHECK(rmdir(real_dir) == 0);
}

static void write_exec_script(const char *path) {
    int fd = rewind_raw_open(path, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    CHECK(fd >= 0);
    const char script[] = "#!/bin/sh\nexit 0\n";
    ssize_t wr = write(fd, script, sizeof(script) - 1u);
    CHECK(wr == (ssize_t)(sizeof(script) - 1u));
    CHECK(rewind_raw_close(fd) == 0);
}

static void test_posix_spawn_chdir_and_fchdir_resolution(const char *tmp_dir) {
    reset_trace_state_for_test();

    char trace_base[4096];
    CHECK(snprintf(trace_base, sizeof(trace_base), "%s/spawn_chdir_trace.rwtr", tmp_dir) > 0);
    CHECK(setenv(REWIND_TRACE_ENV_FILE, trace_base, 1) == 0);
    unsetenv(REWIND_TRACE_ENV_SHM);

    char orig_cwd[4096];
    CHECK(getcwd(orig_cwd, sizeof(orig_cwd)) != NULL);

    char base_dir[4096];
    char caller_dir[4096];
    char abs_spawn_dir[4096];
    char rel_nested_dir[4096];
    char fd_spawn_dir[4096];
    char fd_nested_dir[4096];
    char spawnp_dir[4096];
    CHECK(snprintf(base_dir, sizeof(base_dir), "%s/af_gbn_06", tmp_dir) > 0);
    CHECK(snprintf(caller_dir, sizeof(caller_dir), "%s/caller_cwd", base_dir) > 0);
    CHECK(snprintf(abs_spawn_dir, sizeof(abs_spawn_dir), "%s/abs_spawn_dir", base_dir) > 0);
    CHECK(snprintf(rel_nested_dir, sizeof(rel_nested_dir), "%s/rel_sub/inner", caller_dir) > 0);
    CHECK(snprintf(fd_spawn_dir, sizeof(fd_spawn_dir), "%s/fd_spawn_dir", base_dir) > 0);
    CHECK(snprintf(fd_nested_dir, sizeof(fd_nested_dir), "%s/nested", fd_spawn_dir) > 0);
    CHECK(snprintf(spawnp_dir, sizeof(spawnp_dir), "%s/spawnp_dir", base_dir) > 0);

    CHECK(mkdir(base_dir, 0755) == 0);
    CHECK(mkdir(caller_dir, 0755) == 0);
    CHECK(mkdir(abs_spawn_dir, 0755) == 0);
    char rel_sub_dir[4096];
    CHECK(snprintf(rel_sub_dir, sizeof(rel_sub_dir), "%s/rel_sub", caller_dir) > 0);
    CHECK(mkdir(rel_sub_dir, 0755) == 0);
    CHECK(mkdir(rel_nested_dir, 0755) == 0);
    CHECK(mkdir(fd_spawn_dir, 0755) == 0);
    CHECK(mkdir(fd_nested_dir, 0755) == 0);
    CHECK(mkdir(spawnp_dir, 0755) == 0);

    char abs_tool[4096];
    char inner_tool[4096];
    char fd_tool[4096];
    char spawnp_rel_tool[4096];
    char spawnp_path_tool[4096];
#if defined(__APPLE__)
    char caller_spawnp_decoy[4096];
#endif
    CHECK(snprintf(abs_tool, sizeof(abs_tool), "%s/abs_tool", abs_spawn_dir) > 0);
    CHECK(snprintf(inner_tool, sizeof(inner_tool), "%s/inner_tool", rel_nested_dir) > 0);
    CHECK(snprintf(fd_tool, sizeof(fd_tool), "%s/fd_tool", fd_nested_dir) > 0);
    CHECK(snprintf(spawnp_rel_tool, sizeof(spawnp_rel_tool), "%s/spawnp_rel", spawnp_dir) > 0);
    CHECK(snprintf(spawnp_path_tool, sizeof(spawnp_path_tool), "%s/spawnp_cmd", spawnp_dir) > 0);
    write_exec_script(abs_tool);
    write_exec_script(inner_tool);
    write_exec_script(fd_tool);
    write_exec_script(spawnp_rel_tool);
    write_exec_script(spawnp_path_tool);
#if defined(__APPLE__)
    /* On macOS, posix_spawnp searches relative PATH='.' in caller_dir before handing
     * './spawnp_cmd' to __posix_spawn, which then executes file_actions (chdir(spawnp_dir))
     * first; giving the caller copy exit 42 proves spawnp_dir/spawnp_cmd executed. */
    CHECK(snprintf(caller_spawnp_decoy, sizeof(caller_spawnp_decoy), "%s/spawnp_cmd", caller_dir) > 0);
    {
        FILE *df = fopen(caller_spawnp_decoy, "w");
        CHECK(df != NULL);
        CHECK(fputs("#!/bin/sh\nexit 42\n", df) >= 0);
        CHECK(fclose(df) == 0);
        CHECK(chmod(caller_spawnp_decoy, 0755) == 0);
    }
#endif

    char canon_abs_tool[4096];
    char canon_inner_tool[4096];
    char canon_fd_tool[4096];
    char canon_spawnp_rel[4096];
    char canon_spawnp_cmd[4096];
    char canon_caller_dir[4096];
    char canon_fd_spawn_dir[4096];
    CHECK(realpath(abs_tool, canon_abs_tool) != NULL);
    CHECK(realpath(inner_tool, canon_inner_tool) != NULL);
    CHECK(realpath(fd_tool, canon_fd_tool) != NULL);
    CHECK(realpath(spawnp_rel_tool, canon_spawnp_rel) != NULL);
    CHECK(realpath(spawnp_path_tool, canon_spawnp_cmd) != NULL);
    CHECK(realpath(caller_dir, canon_caller_dir) != NULL);
    CHECK(realpath(fd_spawn_dir, canon_fd_spawn_dir) != NULL);

    CHECK(chdir(caller_dir) == 0);
    CHECK(rewind_trace_sink_ready());

    extern char **environ;

    /* 1. posix_spawn with addchdir_np(abs_spawn_dir) and relative "./abs_tool". */
    {
        posix_spawn_file_actions_t fa;
        CHECK(TEST_SPAWN_FA_INIT(&fa) == 0);
        CHECK(TEST_SPAWN_FA_ADDCHDIR_NP(&fa, abs_spawn_dir) == 0);
        char *argv[] = {"abs_tool", NULL};
        pid_t child = -1;
        CHECK(TEST_POSIX_SPAWN(&child, "./abs_tool", &fa, NULL, argv, environ) == 0);
        int status = 0;
        CHECK(waitpid(child, &status, 0) == child);
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
        CHECK(TEST_SPAWN_FA_DESTROY(&fa) == 0);
    }

    /* 2. posix_spawn with chained relative addchdir_np("rel_sub") -> addchdir_np("inner"). */
    {
        posix_spawn_file_actions_t fa;
        CHECK(TEST_SPAWN_FA_INIT(&fa) == 0);
        CHECK(TEST_SPAWN_FA_ADDCHDIR_NP(&fa, "rel_sub") == 0);
        CHECK(TEST_SPAWN_FA_ADDCHDIR_NP(&fa, "inner") == 0);
        char *argv[] = {"inner_tool", NULL};
        pid_t child = -1;
        CHECK(TEST_POSIX_SPAWN(&child, "./inner_tool", &fa, NULL, argv, environ) == 0);
        int status = 0;
        CHECK(waitpid(child, &status, 0) == child);
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
        CHECK(TEST_SPAWN_FA_DESTROY(&fa) == 0);
    }

    /* 3. posix_spawn with addfchdir_np(dir_fd) + relative addchdir_np("nested"). */
    {
        int dir_fd = rewind_raw_open(fd_spawn_dir, O_RDONLY, 0);
        CHECK(dir_fd >= 0);
        posix_spawn_file_actions_t fa;
        CHECK(TEST_SPAWN_FA_INIT(&fa) == 0);
        CHECK(TEST_SPAWN_FA_ADDFCHDIR_NP(&fa, dir_fd) == 0);
        CHECK(TEST_SPAWN_FA_ADDCHDIR_NP(&fa, "nested") == 0);
        char *argv[] = {"fd_tool", NULL};
        pid_t child = -1;
        CHECK(TEST_POSIX_SPAWN(&child, "./fd_tool", &fa, NULL, argv, environ) == 0);
        int status = 0;
        CHECK(waitpid(child, &status, 0) == child);
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
        CHECK(TEST_SPAWN_FA_DESTROY(&fa) == 0);
        CHECK(rewind_raw_close(dir_fd) == 0);
    }

    /* 4. posix_spawnp with addchdir_np: relative path containing '/' and bare cmd in PATH='.:/usr/bin'. */
    {
        const char *old_path_env = getenv("PATH");
        char *saved_path_env = old_path_env != NULL ? strdup(old_path_env) : NULL;
        CHECK(setenv("PATH", ".:/bin:/usr/bin", 1) == 0);

        posix_spawn_file_actions_t fa;
        CHECK(TEST_SPAWN_FA_INIT(&fa) == 0);
        CHECK(TEST_SPAWN_FA_ADDCHDIR_NP(&fa, spawnp_dir) == 0);

        char *argv1[] = {"spawnp_rel", NULL};
        pid_t c1 = -1;
        CHECK(TEST_POSIX_SPAWNP(&c1, "./spawnp_rel", &fa, NULL, argv1, environ) == 0);
        int st1 = 0;
        CHECK(waitpid(c1, &st1, 0) == c1);
        CHECK(WIFEXITED(st1) && WEXITSTATUS(st1) == 0);

        char *argv2[] = {"spawnp_cmd", NULL};
        pid_t c2 = -1;
        CHECK(TEST_POSIX_SPAWNP(&c2, "spawnp_cmd", &fa, NULL, argv2, environ) == 0);
        int st2 = 0;
        CHECK(waitpid(c2, &st2, 0) == c2);
        CHECK(WIFEXITED(st2) && WEXITSTATUS(st2) == 0);

        CHECK(TEST_SPAWN_FA_DESTROY(&fa) == 0);
        if (saved_path_env != NULL) {
            CHECK(setenv("PATH", saved_path_env, 1) == 0);
            free(saved_path_env);
        } else {
            unsetenv("PATH");
        }
    }

    /* 5. Unresolvable fchdir fd emits <unresolved-spawn-cwd>/... rather than caller cwd. */
    {
        int closed_fd = rewind_raw_open(fd_spawn_dir, O_RDONLY, 0);
        CHECK(closed_fd >= 0);
        posix_spawn_file_actions_t fa;
        CHECK(TEST_SPAWN_FA_INIT(&fa) == 0);
        CHECK(TEST_SPAWN_FA_ADDFCHDIR_NP(&fa, closed_fd) == 0);
        CHECK(rewind_raw_close(closed_fd) == 0);

        char *argv[] = {"missing_tool", NULL};
        pid_t child = -1;
        int rc = TEST_POSIX_SPAWN(&child, "./missing_tool", &fa, NULL, argv, environ);
        if (rc == 0 && child > 0) {
            int st = 0;
            (void)waitpid(child, &st, 0);
        }
        CHECK(TEST_SPAWN_FA_DESTROY(&fa) == 0);
    }

    char expected_abs_req[4096];
    char expected_inner_req[4096];
    char expected_fd_req[4096];
    char expected_spawnp_rel_req[4096];
    char expected_spawnp_cmd_req[4096];
    char wrong_caller_abs_req[4096];
    char wrong_caller_missing_req[4096];
    CHECK(snprintf(expected_abs_req, sizeof(expected_abs_req), "%s/abs_tool", abs_spawn_dir) > 0);
    CHECK(snprintf(expected_inner_req, sizeof(expected_inner_req), "%s/rel_sub/inner/inner_tool",
                   canon_caller_dir) > 0);
    CHECK(snprintf(expected_fd_req, sizeof(expected_fd_req), "%s/nested/fd_tool",
                   canon_fd_spawn_dir) > 0);
    CHECK(snprintf(expected_spawnp_rel_req, sizeof(expected_spawnp_rel_req), "%s/spawnp_rel",
                   spawnp_dir) > 0);
    CHECK(snprintf(expected_spawnp_cmd_req, sizeof(expected_spawnp_cmd_req), "%s/spawnp_cmd",
                   spawnp_dir) > 0);
    CHECK(snprintf(wrong_caller_abs_req, sizeof(wrong_caller_abs_req), "%s/abs_tool",
                   canon_caller_dir) > 0);
    CHECK(snprintf(wrong_caller_missing_req, sizeof(wrong_caller_missing_req), "%s/missing_tool",
                   canon_caller_dir) > 0);

    CHECK(trace_file_count_pair(g_trace_file_path, REWIND_TRACE_OP_EXEC, expected_abs_req,
                                canon_abs_tool) == 1u);
    CHECK(trace_file_count_pair(g_trace_file_path, REWIND_TRACE_OP_EXEC, wrong_caller_abs_req,
                                NULL) == 0u);
    CHECK(trace_file_count_pair(g_trace_file_path, REWIND_TRACE_OP_EXEC, expected_inner_req,
                                canon_inner_tool) == 1u);
    CHECK(trace_file_count_pair(g_trace_file_path, REWIND_TRACE_OP_EXEC, expected_fd_req,
                                canon_fd_tool) == 1u);
    CHECK(trace_file_count_pair(g_trace_file_path, REWIND_TRACE_OP_EXEC, expected_spawnp_rel_req,
                                canon_spawnp_rel) == 1u);
    CHECK(trace_file_count_pair(g_trace_file_path, REWIND_TRACE_OP_EXEC, expected_spawnp_cmd_req,
                                canon_spawnp_cmd) == 1u);
    CHECK(trace_file_count_pair(g_trace_file_path, REWIND_TRACE_OP_EXEC,
                                "<unresolved-spawn-cwd>/./missing_tool", NULL) == 1u);
    CHECK(trace_file_count_pair(g_trace_file_path, REWIND_TRACE_OP_EXEC, wrong_caller_missing_req,
                                NULL) == 0u);

    int sink_fd = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    CHECK(TEST_CLOSE(sink_fd) == 0);
    CHECK(chdir(orig_cwd) == 0);

    CHECK(unlink(g_trace_file_path) == 0);
    CHECK(unlink(abs_tool) == 0);
    CHECK(unlink(inner_tool) == 0);
    CHECK(unlink(fd_tool) == 0);
    CHECK(unlink(spawnp_rel_tool) == 0);
    CHECK(unlink(spawnp_path_tool) == 0);
#if defined(__APPLE__)
    CHECK(unlink(caller_spawnp_decoy) == 0);
#endif
    CHECK(rmdir(spawnp_dir) == 0);
    CHECK(rmdir(fd_nested_dir) == 0);
    CHECK(rmdir(fd_spawn_dir) == 0);
    CHECK(rmdir(rel_nested_dir) == 0);
    CHECK(rmdir(rel_sub_dir) == 0);
    CHECK(rmdir(caller_dir) == 0);
    CHECK(rmdir(abs_spawn_dir) == 0);
    CHECK(rmdir(base_dir) == 0);
}

int main(void) {
    char tmp_dir[] = "/tmp/rewind-trace-test.XXXXXX";
    CHECK(mkdtemp(tmp_dir) != NULL);

    char trace_base[4096];
    int n = snprintf(trace_base, sizeof(trace_base), "%s/trace.rwtr", tmp_dir);
    CHECK(n > 0 && (size_t)n < sizeof(trace_base));

    CHECK(setenv(REWIND_TRACE_ENV_FILE, trace_base, 1) == 0);
    unsetenv(REWIND_TRACE_ENV_SHM);

    CHECK(rewind_trace_sink_ready());
    int sink_fd = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    CHECK(sink_fd >= 0);

    /* 1. Deterministic test: hold g_trace_fd_lock with g_trace_fd invalidated
     *    before dup2(-1, sink_fd) fails and restores sink_fd; verify concurrent
     *    worker calling rewind_trace_sink_ready() + emit does NOT drop its event. */
    rewind_lock_trace_fd();
    int invalidated = rewind_invalidate_trace_fd_if_matches(sink_fd);
    CHECK(invalidated == sink_fd);
    CHECK(atomic_load_explicit(&g_trace_fd, memory_order_acquire) == -1);

    ConcurrentEmitArgs worker_args = {
        .path = "/tmp/concurrent_during_dup2.txt",
        .ready_result = false,
    };
    pthread_t th;
    CHECK(pthread_create(&th, NULL, concurrent_emit_worker, &worker_args) == 0);

    struct timespec ts = {0, 20000000L}; /* 20ms */
    (void)nanosleep(&ts, NULL);

    int dup_rc = dup2(-1, sink_fd);
    int dup_err = errno;
    CHECK(dup_rc == -1);
    CHECK(rewind_dup_error_leaves_fd_intact(dup_err));
    rewind_handle_trace_fd_invalidation_locked(invalidated, dup_rc, true);
    CHECK(atomic_load_explicit(&g_trace_fd, memory_order_acquire) == sink_fd);
    rewind_unlock_trace_fd();

    CHECK(pthread_join(th, NULL) == 0);
    CHECK(worker_args.ready_result);

    uint32_t hdr_flags = 0;
    CHECK(trace_file_contains_path(g_trace_file_path,
                                   "/tmp/concurrent_during_dup2.txt",
                                   &hdr_flags));
    CHECK(hdr_flags == 0u);

    /* 2. Concurrent stress test: repeated failed dup2(-1, sink_fd) vs emits. */
    const int iters = 300;
    StressDupArgs stress_args = {.sink_fd = sink_fd, .iterations = iters};
    pthread_t dup_th;
    CHECK(pthread_create(&dup_th, NULL, stress_failed_dup2_worker, &stress_args) == 0);

    for (int i = 0; i < iters; i++) {
        char p[64];
        int pn = snprintf(p, sizeof(p), "/tmp/stress_%04d.txt", i);
        CHECK(pn > 0 && (size_t)pn < sizeof(p));
        CHECK(rewind_trace_sink_ready());
        rewind_trace_emit(REWIND_TRACE_OP_OPEN, p);
    }

    CHECK(pthread_join(dup_th, NULL) == 0);
    for (int i = 0; i < iters; i++) {
        char p[64];
        snprintf(p, sizeof(p), "/tmp/stress_%04d.txt", i);
        CHECK(trace_file_contains_path(g_trace_file_path, p, &hdr_flags));
        CHECK(hdr_flags == 0u);
    }

    /* 3. Real close(sink_fd) must mark header incomplete and disable sink. */
#if defined(__APPLE__)
    CHECK(rewind_close(sink_fd) == 0);
#else
    CHECK(close(sink_fd) == 0);
#endif
    CHECK(!rewind_trace_sink_ready());
    CHECK(trace_file_contains_path(g_trace_file_path,
                                   "/tmp/concurrent_during_dup2.txt",
                                   &hdr_flags));
    CHECK((hdr_flags & REWIND_TRACE_HDR_FLAG_INCOMPLETE) != 0u);

    unlink(g_trace_file_path);

    test_file_sink_invalidation_after_rename_and_unlink(tmp_dir);
    test_ambiguous_close_failure_does_not_adopt_reused_fd(tmp_dir);
    test_shm_acquire_slots_exact_full_ring();
    test_symlink_resolution_and_dedup_on_repoint(tmp_dir);
    test_lstat_trailing_slash_follows_directory_symlink(tmp_dir);
    test_relative_trace_dest_across_fork_and_chdir(tmp_dir);
    test_rename_destination_canonicalizes_parent_when_leaf_missing(tmp_dir);
    test_following_missing_leaf_and_dangling_symlink_resolution(tmp_dir);
    test_open_excl_and_fopen_x_do_not_follow_symlinks(tmp_dir);
    test_posix_spawn_chdir_and_fchdir_resolution(tmp_dir);

    rmdir(tmp_dir);
    printf("PASS: rewind_trace_test\n");
    return 0;
}
