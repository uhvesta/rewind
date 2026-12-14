#include "rewind_trace.c"

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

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
    for (size_t i = 0; i < n_slots; i++) {
        RewindTraceSlot slot;
        CHECK(rewind_pread_exact(fd, &slot, sizeof(slot),
                                 (off_t)(sizeof(hdr) + i * sizeof(slot))));
        if ((slot.flags & REWIND_TRACE_FLAG_COMMITTED) != 0 &&
            slot.path_len == needle_len &&
            memcmp(slot.path, needle, needle_len) == 0) {
            found = true;
            break;
        }
    }

    (void)rewind_raw_close(fd);
    return found;
}

#if defined(__APPLE__)
#define TEST_CLOSE(fd) rewind_close(fd)
#define TEST_DUP2(oldfd, newfd) rewind_dup2(oldfd, newfd)
#else
#define TEST_CLOSE(fd) close(fd)
#define TEST_DUP2(oldfd, newfd) dup2(oldfd, newfd)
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

    rmdir(tmp_dir);
    printf("PASS: rewind_trace_test\n");
    return 0;
}
