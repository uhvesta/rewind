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
    rmdir(tmp_dir);
    printf("PASS: rewind_trace_test\n");
    return 0;
}
