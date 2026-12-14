#if defined(__linux__)
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#elif defined(__APPLE__)
#ifndef _DARWIN_C_SOURCE
#define _DARWIN_C_SOURCE
#endif
#endif

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <spawn.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

#if defined(__linux__)
#include <dlfcn.h>
#endif

#include "rewind_trace_ring.h"

#define REWIND_DEDUP_SIZE 16384u
#define REWIND_DEDUP_MASK (REWIND_DEDUP_SIZE - 1u)
#define REWIND_DEDUP_MAX_PROBES 8u
#define REWIND_MAX_EVENT_SLOTS 24u

static _Thread_local int t_in_hook = 0;

static _Atomic uint64_t g_dedup_table[REWIND_DEDUP_SIZE];
static _Atomic uint32_t g_cached_pid = 0;

typedef struct {
    _Atomic uintptr_t owner;
    uint32_t depth;
} RewindReentrantLock;

static RewindReentrantLock g_init_lock = {0};
static _Atomic int g_init_state = 0;
static pthread_once_t g_atfork_once = PTHREAD_ONCE_INIT;

static RewindTraceRingHeader *g_shm_ring = NULL;
static uint32_t g_shm_slot_mask = 0;

static _Atomic int g_trace_fd = -1;
static RewindReentrantLock g_trace_fd_lock = {0};
static _Atomic uint32_t g_trace_fd_writers = 0;
static _Atomic uint64_t g_file_seq = 0;

static inline bool rewind_open_needs_mode(int oflag) {
    if ((oflag & O_CREAT) != 0) {
        return true;
    }
#ifdef O_TMPFILE
    if ((oflag & O_TMPFILE) == O_TMPFILE) {
        return true;
    }
#endif
    return false;
}

#if defined(__linux__)

typedef int (*rewind_real_open_t)(const char *, int, ...);
typedef int (*rewind_real_openat_t)(int, const char *, int, ...);
typedef FILE *(*rewind_real_fopen_t)(const char *, const char *);
typedef int (*rewind_real_stat_t)(const char *, struct stat *);
typedef int (*rewind_real_lstat_t)(const char *, struct stat *);
typedef int (*rewind_real_execve_t)(const char *, char *const[], char *const[]);
typedef int (*rewind_real_posix_spawn_t)(pid_t *, const char *,
                                         const posix_spawn_file_actions_t *,
                                         const posix_spawnattr_t *,
                                         char *const[], char *const[]);
typedef int (*rewind_real_rename_t)(const char *, const char *);
typedef int (*rewind_real_renameat_t)(int, const char *, int, const char *);
typedef int (*rewind_real_close_t)(int);
typedef int (*rewind_real_dup2_t)(int, int);
typedef int (*rewind_real_dup3_t)(int, int, int);
#if defined(__GLIBC__) && (__GLIBC__ > 2 || (__GLIBC__ == 2 && __GLIBC_MINOR__ >= 34))
typedef int (*rewind_real_close_range_t)(unsigned int, unsigned int, int);
#endif

#define REWIND_DEFINE_RESOLVER(fn_type, name, sym)                            \
    static fn_type resolve_real_##name(void) {                                \
        static _Atomic(fn_type) cached = NULL;                                \
        fn_type fn = atomic_load_explicit(&cached, memory_order_acquire);     \
        if (fn == NULL) {                                                     \
            fn = (fn_type)dlsym(RTLD_NEXT, sym);                              \
            if (fn != NULL) {                                                 \
                atomic_store_explicit(&cached, fn, memory_order_release);     \
            }                                                                 \
        }                                                                     \
        return fn;                                                            \
    }

REWIND_DEFINE_RESOLVER(rewind_real_open_t, open, "open")
REWIND_DEFINE_RESOLVER(rewind_real_openat_t, openat, "openat")
REWIND_DEFINE_RESOLVER(rewind_real_fopen_t, fopen, "fopen")
REWIND_DEFINE_RESOLVER(rewind_real_stat_t, stat, "stat")
REWIND_DEFINE_RESOLVER(rewind_real_lstat_t, lstat, "lstat")
REWIND_DEFINE_RESOLVER(rewind_real_execve_t, execve, "execve")
REWIND_DEFINE_RESOLVER(rewind_real_posix_spawn_t, posix_spawn, "posix_spawn")
REWIND_DEFINE_RESOLVER(rewind_real_rename_t, rename, "rename")
REWIND_DEFINE_RESOLVER(rewind_real_renameat_t, renameat, "renameat")
REWIND_DEFINE_RESOLVER(rewind_real_close_t, close, "close")
REWIND_DEFINE_RESOLVER(rewind_real_dup2_t, dup2, "dup2")
REWIND_DEFINE_RESOLVER(rewind_real_dup3_t, dup3, "dup3")
#if defined(__GLIBC__) && (__GLIBC__ > 2 || (__GLIBC__ == 2 && __GLIBC_MINOR__ >= 34))
REWIND_DEFINE_RESOLVER(rewind_real_close_range_t, close_range, "close_range")
#endif

static int rewind_raw_open(const char *path, int oflag, mode_t mode) {
    rewind_real_open_t real_fn = resolve_real_open();
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    if (rewind_open_needs_mode(oflag)) {
        return real_fn(path, oflag, mode);
    }
    return real_fn(path, oflag, 0);
}

static int rewind_raw_stat(const char *path, struct stat *buf) {
    rewind_real_stat_t real_fn = resolve_real_stat();
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    return real_fn(path, buf);
}

static int rewind_raw_close(int fd) {
    rewind_real_close_t real_fn = resolve_real_close();
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    return real_fn(fd);
}

#elif defined(__APPLE__)

static int rewind_raw_open(const char *path, int oflag, mode_t mode) {
    if (rewind_open_needs_mode(oflag)) {
        return open(path, oflag, mode);
    }
    return open(path, oflag);
}

static int rewind_raw_stat(const char *path, struct stat *buf) {
    return stat(path, buf);
}

static int rewind_raw_close(int fd) {
    return close(fd);
}

#endif

static int rewind_invalidate_trace_fd_if_matches(int target_fd) {
    if (target_fd < 0) {
        return -1;
    }
    int expected = target_fd;
    if (!atomic_compare_exchange_strong_explicit(
            &g_trace_fd, &expected, -1,
            memory_order_seq_cst, memory_order_relaxed)) {
        return -1;
    }
    int saved_errno = errno;
    while (atomic_load_explicit(&g_trace_fd_writers, memory_order_seq_cst) != 0u) {
        sched_yield();
    }
    errno = saved_errno;
    return target_fd;
}

static bool rewind_dup_error_leaves_fd_intact(int err) {
    return err == EBADF || err == EINVAL || err == EMFILE ||
           err == ENOMEM || err == EBUSY;
}

static void rewind_maybe_restore_trace_fd(int invalidated_fd, bool fd_intact) {
    if (invalidated_fd < 0 || !fd_intact) {
        return;
    }
    int saved_errno = errno;
    if (fcntl(invalidated_fd, F_GETFD) >= 0) {
        int expected = -1;
        atomic_compare_exchange_strong_explicit(
            &g_trace_fd, &expected, invalidated_fd,
            memory_order_release, memory_order_relaxed);
    }
    errno = saved_errno;
}

#if defined(__linux__) && defined(__GLIBC__) && \
    (__GLIBC__ > 2 || (__GLIBC__ == 2 && __GLIBC_MINOR__ >= 34))
static int rewind_invalidate_trace_fd_if_in_range(unsigned int first,
                                                  unsigned int last,
                                                  int flags) {
#ifdef CLOSE_RANGE_CLOEXEC
    const unsigned int cloexec_flag = (unsigned int)CLOSE_RANGE_CLOEXEC;
#else
    const unsigned int cloexec_flag = (1U << 2);
#endif
    if (((unsigned int)flags & cloexec_flag) != 0u || first > last) {
        return -1;
    }
    int cur = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    if (cur < 0) {
        return -1;
    }
    unsigned int ufd = (unsigned int)cur;
    if (ufd >= first && ufd <= last) {
        return rewind_invalidate_trace_fd_if_matches(cur);
    }
    return -1;
}

static bool rewind_close_range_error_leaves_fd_intact(int err) {
    return err == EINVAL || err == ENOSYS || err == ENOMEM ||
           err == EPERM || err == EACCES;
}
#endif

static inline uint32_t rewind_get_pid(void) {
    uint32_t pid = atomic_load_explicit(&g_cached_pid, memory_order_relaxed);
    if (pid == 0u) {
        pid = (uint32_t)getpid();
        atomic_store_explicit(&g_cached_pid, pid, memory_order_relaxed);
    }
    return pid;
}

static uint64_t rewind_fnv1a_path(uint8_t opcode, const char *path, size_t len) {
    uint64_t h = 14695981039346656037ULL;
    h ^= (uint64_t)opcode;
    h *= 1099511628211ULL;
    for (size_t i = 0; i < len; i++) {
        h ^= (uint64_t)(uint8_t)path[i];
        h *= 1099511628211ULL;
    }
    return h == 0u ? 1ULL : h;
}

static bool rewind_dedup_seen(uint8_t opcode, const char *path, size_t len) {
    uint64_t h = rewind_fnv1a_path(opcode, path, len);
    uint32_t base = (uint32_t)(h & REWIND_DEDUP_MASK);

    for (uint32_t i = 0; i < REWIND_DEDUP_MAX_PROBES; i++) {
        uint32_t idx = (base + i) & REWIND_DEDUP_MASK;
        uint64_t cur = atomic_load_explicit(&g_dedup_table[idx], memory_order_relaxed);
        if (cur == h) {
            return true;
        }
        if (cur == 0u) {
            uint64_t expected = 0u;
            if (atomic_compare_exchange_strong_explicit(
                    &g_dedup_table[idx], &expected, h, memory_order_relaxed,
                    memory_order_relaxed)) {
                return false;
            }
            if (expected == h) {
                return true;
            }
        }
    }

    atomic_store_explicit(&g_dedup_table[base], h, memory_order_relaxed);
    return false;
}

static uintptr_t rewind_thread_token(void) {
    uintptr_t tok = (uintptr_t)pthread_self();
    return tok == 0u ? (uintptr_t)1u : tok;
}

static void rewind_reentrant_lock(RewindReentrantLock *lock) {
    uintptr_t self = rewind_thread_token();
    if (atomic_load_explicit(&lock->owner, memory_order_relaxed) == self) {
        lock->depth++;
        return;
    }
    uint32_t spins = 0u;
    uintptr_t expected = 0u;
    while (!atomic_compare_exchange_weak_explicit(
               &lock->owner, &expected, self,
               memory_order_acquire, memory_order_relaxed)) {
        expected = 0u;
        spins++;
        if ((spins & 63u) == 0u) {
            int saved_errno = errno;
            sched_yield();
            errno = saved_errno;
        }
    }
}

static void rewind_reentrant_unlock(RewindReentrantLock *lock) {
    uintptr_t self = rewind_thread_token();
    if (atomic_load_explicit(&lock->owner, memory_order_relaxed) != self) {
        return;
    }
    if (lock->depth > 0u) {
        lock->depth--;
        return;
    }
    atomic_store_explicit(&lock->owner, 0u, memory_order_release);
}

static void rewind_lock_init(void) {
    rewind_reentrant_lock(&g_init_lock);
}

static void rewind_unlock_init(void) {
    rewind_reentrant_unlock(&g_init_lock);
}

static void rewind_lock_trace_fd(void) {
    rewind_reentrant_lock(&g_trace_fd_lock);
}

static void rewind_unlock_trace_fd(void) {
    rewind_reentrant_unlock(&g_trace_fd_lock);
}

static void rewind_cleanup_unlock_trace_fd(void *arg) {
    (void)arg;
    rewind_unlock_trace_fd();
}

static void rewind_atfork_prepare(void) {
    rewind_lock_init();
    rewind_lock_trace_fd();
}

static void rewind_atfork_parent(void) {
    rewind_unlock_trace_fd();
    rewind_unlock_init();
}

static void rewind_atfork_child(void) {
    atomic_store_explicit(&g_cached_pid, 0u, memory_order_relaxed);
    for (uint32_t i = 0; i < REWIND_DEDUP_SIZE; i++) {
        atomic_store_explicit(&g_dedup_table[i], 0u, memory_order_relaxed);
    }
    int trace_fd = atomic_exchange_explicit(&g_trace_fd, -1, memory_order_acq_rel);
    atomic_store_explicit(&g_trace_fd_writers, 0u, memory_order_relaxed);
    if (trace_fd >= 0) {
        rewind_raw_close(trace_fd);
    }
    if (g_shm_ring == NULL) {
        atomic_store_explicit(&g_file_seq, 0u, memory_order_relaxed);
        atomic_store_explicit(&g_init_state, 0, memory_order_release);
    }
    rewind_unlock_trace_fd();
    rewind_unlock_init();
}

static void rewind_register_atfork(void) {
    pthread_atfork(rewind_atfork_prepare, rewind_atfork_parent, rewind_atfork_child);
}

static uint32_t rewind_parse_slot_count(void) {
    const char *env = getenv(REWIND_TRACE_ENV_SLOTS);
    if (env == NULL || env[0] == '\0') {
        return REWIND_TRACE_DEFAULT_SLOTS;
    }
    char *end = NULL;
    errno = 0;
    unsigned long val = strtoul(env, &end, 10);
    if (errno != 0 || end == env || *end != '\0') {
        return REWIND_TRACE_DEFAULT_SLOTS;
    }
    if (val < 64ul || val > (1ul << 24) || (val & (val - 1ul)) != 0ul) {
        return REWIND_TRACE_DEFAULT_SLOTS;
    }
    return (uint32_t)val;
}

static bool rewind_init_shm(void) {
    const char *shm_name = getenv(REWIND_TRACE_ENV_SHM);
    if (shm_name == NULL || shm_name[0] == '\0') {
        return false;
    }

    int fd = shm_open(shm_name, O_RDWR | O_CREAT, 0600);
    if (fd < 0) {
        return false;
    }

    uint32_t slot_count = rewind_parse_slot_count();
    size_t expected_size = rewind_trace_ring_byte_size(slot_count);

    struct stat st;
    if (fstat(fd, &st) != 0) {
        rewind_raw_close(fd);
        return false;
    }
    size_t map_size = expected_size;
    if (st.st_size < (off_t)expected_size) {
        if (ftruncate(fd, (off_t)expected_size) != 0) {
            rewind_raw_close(fd);
            return false;
        }
    } else {
        map_size = (size_t)st.st_size;
    }

    void *addr = mmap(NULL, map_size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    rewind_raw_close(fd);
    if (addr == MAP_FAILED) {
        return false;
    }

    RewindTraceRingHeader *hdr = (RewindTraceRingHeader *)addr;
    if (memcmp(hdr->magic, REWIND_TRACE_MAGIC, REWIND_TRACE_MAGIC_LEN) != 0) {
        hdr->version = REWIND_TRACE_VERSION;
        hdr->slot_size = REWIND_TRACE_SLOT_SIZE;
        hdr->slot_count = slot_count;
        hdr->flags = 0u;
        atomic_store_explicit(&hdr->head, 0u, memory_order_relaxed);
        atomic_store_explicit(&hdr->dropped, 0u, memory_order_relaxed);
        atomic_store_explicit(&hdr->written, 0u, memory_order_relaxed);
        memset(hdr->reserved, 0, sizeof(hdr->reserved));
        atomic_thread_fence(memory_order_release);
        memcpy(hdr->magic, REWIND_TRACE_MAGIC, REWIND_TRACE_MAGIC_LEN);
        atomic_thread_fence(memory_order_release);
    }

    uint32_t active_slots = hdr->slot_count;
    if (active_slots < 64u || (active_slots & (active_slots - 1u)) != 0u ||
        rewind_trace_ring_byte_size(active_slots) > map_size) {
        active_slots = slot_count;
    }

    g_shm_ring = hdr;
    g_shm_slot_mask = active_slots - 1u;
    return true;
}

static void rewind_write_all(int fd, const void *buf, size_t len) {
    const uint8_t *p = (const uint8_t *)buf;
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, p + off, len - off);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }
        if (n == 0) {
            break;
        }
        off += (size_t)n;
    }
}

static bool rewind_init_file(void) {
    const char *file_env = getenv(REWIND_TRACE_ENV_FILE);
    if (file_env == NULL || file_env[0] == '\0') {
        return false;
    }

    uint32_t pid = rewind_get_pid();
    char path_buf[4096];
    struct stat st;
    int n;

    if (rewind_raw_stat(file_env, &st) == 0 && S_ISDIR(st.st_mode)) {
        size_t dir_len = strlen(file_env);
        while (dir_len > 1u && file_env[dir_len - 1u] == '/') {
            dir_len--;
        }
        if (dir_len == 1u && file_env[0] == '/') {
            n = snprintf(path_buf, sizeof(path_buf), "/rewind-trace.%u.bin", pid);
        } else {
            n = snprintf(path_buf, sizeof(path_buf), "%.*s/rewind-trace.%u.bin",
                         (int)dir_len, file_env, pid);
        }
    } else {
        n = snprintf(path_buf, sizeof(path_buf), "%s.%u", file_env, pid);
    }

    if (n <= 0 || (size_t)n >= sizeof(path_buf)) {
        return false;
    }

    rewind_lock_trace_fd();
    int fd = rewind_raw_open(path_buf, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
    if (fd < 0) {
        rewind_unlock_trace_fd();
        return false;
    }

#ifdef F_DUPFD_CLOEXEC
    int high_fd = fcntl(fd, F_DUPFD_CLOEXEC, 100);
    if (high_fd >= 0) {
        rewind_raw_close(fd);
        fd = high_fd;
    }
#endif

    if (fstat(fd, &st) == 0 && st.st_size == 0) {
        RewindTraceRingHeader hdr;
        memset(&hdr, 0, sizeof(hdr));
        memcpy(hdr.magic, REWIND_TRACE_MAGIC, REWIND_TRACE_MAGIC_LEN);
        hdr.version = REWIND_TRACE_VERSION;
        hdr.slot_size = REWIND_TRACE_SLOT_SIZE;
        hdr.slot_count = 0u;
        rewind_write_all(fd, &hdr, sizeof(hdr));
    }

    atomic_store_explicit(&g_trace_fd, fd, memory_order_release);
    rewind_unlock_trace_fd();
    return true;
}

static void rewind_ensure_init(void) {
    if (atomic_load_explicit(&g_init_state, memory_order_acquire) != 0) {
        return;
    }

    int old_cancel_state = PTHREAD_CANCEL_ENABLE;
    int cancel_rc = pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &old_cancel_state);
    pthread_once(&g_atfork_once, rewind_register_atfork);
    rewind_lock_init();

    if (atomic_load_explicit(&g_init_state, memory_order_relaxed) == 0) {
#if defined(__linux__)
        (void)resolve_real_close();
        (void)resolve_real_dup2();
        (void)resolve_real_dup3();
#if defined(__GLIBC__) && (__GLIBC__ > 2 || (__GLIBC__ == 2 && __GLIBC_MINOR__ >= 34))
        (void)resolve_real_close_range();
#endif
#endif
        if (!rewind_init_shm()) {
            (void)rewind_init_file();
        }
        atomic_store_explicit(&g_init_state, 1, memory_order_release);
    }

    rewind_unlock_init();
    if (cancel_rc == 0) {
        int unused_state = 0;
        pthread_setcancelstate(old_cancel_state, &unused_state);
    }
}

static inline void rewind_populate_slot(RewindTraceSlot *slot,
                                        uint8_t opcode,
                                        const char *chunk,
                                        size_t chunk_len,
                                        uint32_t pid,
                                        uint64_t event_id,
                                        uint8_t flags,
                                        memory_order pub_order) {
    slot->opcode = opcode;
    slot->path_len = (uint16_t)chunk_len;
    slot->pid = pid;
    slot->event_id = event_id;
    if (chunk_len > 0u) {
        memcpy(slot->path, chunk, chunk_len);
    }
    if (chunk_len < REWIND_TRACE_SLOT_PATH_CAP) {
        memset(slot->path + chunk_len, 0, REWIND_TRACE_SLOT_PATH_CAP - chunk_len);
    }
    atomic_store_explicit(&slot->flags, flags, pub_order);
}

static bool rewind_shm_acquire_slots(RewindTraceRingHeader *hdr,
                                     RewindTraceSlot *slots,
                                     uint32_t mask,
                                     uint64_t base,
                                     size_t n_slots) {
    uint64_t slot_count = (uint64_t)mask + 1u;
    uint8_t prev_flags[REWIND_MAX_EVENT_SLOTS];

    if (n_slots > REWIND_MAX_EVENT_SLOTS || n_slots > slot_count) {
        return false;
    }

    uint64_t cur_head = atomic_load_explicit(&hdr->head, memory_order_seq_cst);
    if ((cur_head - base) >= slot_count) {
        return false;
    }

    for (size_t i = 0; i < n_slots; i++) {
        RewindTraceSlot *slot = &slots[(base + (uint64_t)i) & (uint64_t)mask];
        bool acquired = false;
        uint8_t saved_flags = 0u;
        for (uint32_t attempt = 0; attempt < 256u; attempt++) {
            uint8_t cur = atomic_load_explicit(&slot->flags, memory_order_relaxed);
            if ((cur & REWIND_TRACE_FLAG_IN_PROGRESS) == 0u) {
                if (atomic_compare_exchange_strong_explicit(
                        &slot->flags, &cur, (uint8_t)REWIND_TRACE_FLAG_IN_PROGRESS,
                        memory_order_seq_cst, memory_order_relaxed)) {
                    saved_flags = cur;
                    acquired = true;
                    break;
                }
            }
            if ((attempt & 31u) == 31u) {
                sched_yield();
            }
        }
        if (!acquired) {
            for (size_t j = 0; j < i; j++) {
                RewindTraceSlot *prev =
                    &slots[(base + (uint64_t)j) & (uint64_t)mask];
                atomic_store_explicit(&prev->flags, prev_flags[j], memory_order_release);
            }
            return false;
        }

        prev_flags[i] = saved_flags;

        cur_head = atomic_load_explicit(&hdr->head, memory_order_seq_cst);
        bool stale_wrap = ((cur_head - base) >= slot_count);
        bool newer_slot = ((saved_flags & REWIND_TRACE_FLAG_COMMITTED) != 0u &&
                           slot->event_id > base);
        if (stale_wrap || newer_slot) {
            for (size_t j = 0; j <= i; j++) {
                RewindTraceSlot *prev =
                    &slots[(base + (uint64_t)j) & (uint64_t)mask];
                atomic_store_explicit(&prev->flags, prev_flags[j], memory_order_release);
            }
            return false;
        }
    }
    return true;
}

static void rewind_trace_emit(uint8_t opcode, const char *path) {
    if (path == NULL || path[0] == '\0') {
        return;
    }

    if (atomic_load_explicit(&g_init_state, memory_order_acquire) == 0) {
        rewind_ensure_init();
    }
    if (g_shm_ring == NULL &&
        atomic_load_explicit(&g_trace_fd, memory_order_acquire) < 0) {
        return;
    }

    size_t len = strnlen(path, REWIND_TRACE_MAX_PATH_LEN + 1u);
    bool truncated = (len > REWIND_TRACE_MAX_PATH_LEN);
    if (truncated) {
        len = REWIND_TRACE_MAX_PATH_LEN;
    }

    if (rewind_dedup_seen(opcode, path, len)) {
        return;
    }

    size_t n_slots = (len + REWIND_TRACE_SLOT_PATH_CAP - 1u) / REWIND_TRACE_SLOT_PATH_CAP;
    if (n_slots == 0u) {
        n_slots = 1u;
    }

    uint32_t pid = rewind_get_pid();

    if (g_shm_ring != NULL) {
        RewindTraceRingHeader *hdr = g_shm_ring;
        RewindTraceSlot *slots = (RewindTraceSlot *)(hdr + 1);
        uint32_t mask = g_shm_slot_mask;
        uint64_t base = atomic_fetch_add_explicit(&hdr->head, (uint64_t)n_slots,
                                                  memory_order_seq_cst);

        if (!rewind_shm_acquire_slots(hdr, slots, mask, base, n_slots)) {
            atomic_fetch_add_explicit(&hdr->dropped, 1u, memory_order_relaxed);
            return;
        }

        for (size_t i = 0; i < n_slots; i++) {
            size_t offset = i * REWIND_TRACE_SLOT_PATH_CAP;
            size_t rem = len - offset;
            size_t chunk_len =
                rem > REWIND_TRACE_SLOT_PATH_CAP ? REWIND_TRACE_SLOT_PATH_CAP : rem;
            uint8_t slot_op = (i == 0u) ? opcode : (uint8_t)REWIND_TRACE_OP_CONT;
            uint8_t fl = (uint8_t)(REWIND_TRACE_FLAG_COMMITTED |
                                   (i + 1u < n_slots ? REWIND_TRACE_FLAG_MORE : 0u) |
                                   (truncated && i == 0u ? REWIND_TRACE_FLAG_TRUNCATED : 0u));
            RewindTraceSlot *slot = &slots[(base + (uint64_t)i) & (uint64_t)mask];
            rewind_populate_slot(slot, slot_op, path + offset, chunk_len, pid, base,
                                 fl, memory_order_release);
        }

        atomic_fetch_add_explicit(&hdr->written, (uint64_t)n_slots,
                                  memory_order_relaxed);
    } else {
        int fd = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
        if (fd >= 0) {
            int old_cancel_state = PTHREAD_CANCEL_ENABLE;
            int cancel_rc =
                pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &old_cancel_state);
            atomic_fetch_add_explicit(&g_trace_fd_writers, 1u, memory_order_seq_cst);
            fd = atomic_load_explicit(&g_trace_fd, memory_order_seq_cst);
            if (fd >= 0) {
                RewindTraceSlot batch[REWIND_MAX_EVENT_SLOTS];
                uint64_t base = atomic_fetch_add_explicit(&g_file_seq, (uint64_t)n_slots,
                                                          memory_order_relaxed);

                for (size_t i = 0; i < n_slots; i++) {
                    size_t offset = i * REWIND_TRACE_SLOT_PATH_CAP;
                    size_t rem = len - offset;
                    size_t chunk_len =
                        rem > REWIND_TRACE_SLOT_PATH_CAP ? REWIND_TRACE_SLOT_PATH_CAP : rem;
                    uint8_t slot_op = (i == 0u) ? opcode : (uint8_t)REWIND_TRACE_OP_CONT;
                    uint8_t fl = (uint8_t)(REWIND_TRACE_FLAG_COMMITTED |
                                           (i + 1u < n_slots ? REWIND_TRACE_FLAG_MORE : 0u) |
                                           (truncated && i == 0u ? REWIND_TRACE_FLAG_TRUNCATED : 0u));
                    atomic_init(&batch[i].flags, 0u);
                    rewind_populate_slot(&batch[i], slot_op, path + offset, chunk_len, pid,
                                         base, fl, memory_order_relaxed);
                }

                ssize_t nw = write(fd, batch, n_slots * sizeof(RewindTraceSlot));
                (void)nw;
            }
            atomic_fetch_sub_explicit(&g_trace_fd_writers, 1u, memory_order_release);
            if (cancel_rc == 0) {
                int unused_state = 0;
                pthread_setcancelstate(old_cancel_state, &unused_state);
            }
        }
    }
}

static inline uint8_t rewind_open_opcode(int oflag) {
    return (oflag & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC | O_APPEND))
               ? (uint8_t)REWIND_TRACE_OP_OPEN_WRITE
               : (uint8_t)REWIND_TRACE_OP_OPEN;
}

#if defined(__APPLE__)

#define DYLD_INTERPOSE(_replacement, _replacee)                               \
    __attribute__((used)) static struct {                                     \
        const void *replacement;                                              \
        const void *replacee;                                                 \
    } _interpose_##_replacee                                                  \
        __attribute__((section("__DATA,__interpose"))) = {                    \
            (const void *)(unsigned long)&_replacement,                       \
            (const void *)(unsigned long)&_replacee                           \
    };

static void rewind_trace_guarded(uint8_t opcode, const char *path) {
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        rewind_trace_emit(opcode, path);
        t_in_hook = 0;
        errno = saved_errno;
    }
}

static void rewind_trace_guarded_rename(const char *oldpath, const char *newpath) {
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        rewind_trace_emit(REWIND_TRACE_OP_RENAME, oldpath);
        rewind_trace_emit(REWIND_TRACE_OP_RENAME, newpath);
        t_in_hook = 0;
        errno = saved_errno;
    }
}

static int rewind_open(const char *path, int oflag, ...) {
    mode_t mode = 0;
    bool needs_mode = rewind_open_needs_mode(oflag);
    if (needs_mode) {
        va_list ap;
        va_start(ap, oflag);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    rewind_trace_guarded(rewind_open_opcode(oflag), path);
    if (needs_mode) {
        return open(path, oflag, mode);
    }
    return open(path, oflag);
}

static int rewind_openat(int dirfd, const char *path, int oflag, ...) {
    mode_t mode = 0;
    bool needs_mode = rewind_open_needs_mode(oflag);
    if (needs_mode) {
        va_list ap;
        va_start(ap, oflag);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    rewind_trace_guarded(rewind_open_opcode(oflag), path);
    if (needs_mode) {
        return openat(dirfd, path, oflag, mode);
    }
    return openat(dirfd, path, oflag);
}

static FILE *rewind_fopen(const char *path, const char *mode) {
    rewind_trace_guarded(REWIND_TRACE_OP_FOPEN, path);
    return fopen(path, mode);
}

static int rewind_stat(const char *path, struct stat *buf) {
    rewind_trace_guarded(REWIND_TRACE_OP_STAT, path);
    return stat(path, buf);
}

static int rewind_lstat(const char *path, struct stat *buf) {
    rewind_trace_guarded(REWIND_TRACE_OP_STAT, path);
    return lstat(path, buf);
}

static int rewind_execve(const char *path, char *const argv[], char *const envp[]) {
    rewind_trace_guarded(REWIND_TRACE_OP_EXEC, path);
    return execve(path, argv, envp);
}

static int rewind_posix_spawn(pid_t *pid,
                              const char *path,
                              const posix_spawn_file_actions_t *file_actions,
                              const posix_spawnattr_t *attrp,
                              char *const argv[],
                              char *const envp[]) {
    rewind_trace_guarded(REWIND_TRACE_OP_EXEC, path);
    return posix_spawn(pid, path, file_actions, attrp, argv, envp);
}

static int rewind_rename(const char *oldpath, const char *newpath) {
    rewind_trace_guarded_rename(oldpath, newpath);
    return rename(oldpath, newpath);
}

static int rewind_renameat(int olddirfd, const char *oldpath,
                           int newdirfd, const char *newpath) {
    rewind_trace_guarded_rename(oldpath, newpath);
    return renameat(olddirfd, oldpath, newdirfd, newpath);
}

static int rewind_close(int fd) {
    int rc = -1;
    rewind_lock_trace_fd();
    pthread_cleanup_push(rewind_cleanup_unlock_trace_fd, NULL);
    (void)rewind_invalidate_trace_fd_if_matches(fd);
    rc = close(fd);
    pthread_cleanup_pop(1);
    return rc;
}

static int rewind_dup2(int oldfd, int newfd) {
    int rc = -1;
    rewind_lock_trace_fd();
    pthread_cleanup_push(rewind_cleanup_unlock_trace_fd, NULL);
    int invalidated_fd = -1;
    if (oldfd != newfd) {
        invalidated_fd = rewind_invalidate_trace_fd_if_matches(newfd);
    }
    rc = dup2(oldfd, newfd);
    if (rc < 0 && invalidated_fd >= 0) {
        int saved_errno = errno;
        rewind_maybe_restore_trace_fd(
            invalidated_fd, rewind_dup_error_leaves_fd_intact(saved_errno));
        errno = saved_errno;
    }
    pthread_cleanup_pop(1);
    return rc;
}

DYLD_INTERPOSE(rewind_open, open)
DYLD_INTERPOSE(rewind_openat, openat)
DYLD_INTERPOSE(rewind_fopen, fopen)
DYLD_INTERPOSE(rewind_stat, stat)
DYLD_INTERPOSE(rewind_lstat, lstat)
DYLD_INTERPOSE(rewind_execve, execve)
DYLD_INTERPOSE(rewind_posix_spawn, posix_spawn)
DYLD_INTERPOSE(rewind_rename, rename)
DYLD_INTERPOSE(rewind_renameat, renameat)
DYLD_INTERPOSE(rewind_close, close)
DYLD_INTERPOSE(rewind_dup2, dup2)

#elif defined(__linux__)

#define REWIND_RESOLVE_AND_TRACE(real_fn, resolver, trace_stmt)               \
    do {                                                                      \
        if (!t_in_hook) {                                                     \
            int saved_errno = errno;                                          \
            t_in_hook = 1;                                                    \
            (real_fn) = (resolver)();                                         \
            trace_stmt;                                                       \
            t_in_hook = 0;                                                    \
            errno = saved_errno;                                              \
        } else {                                                              \
            (real_fn) = (resolver)();                                         \
        }                                                                     \
    } while (0)

__attribute__((visibility("default")))
int open(const char *path, int oflag, ...) {
    mode_t mode = 0;
    bool needs_mode = rewind_open_needs_mode(oflag);
    if (needs_mode) {
        va_list ap;
        va_start(ap, oflag);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }

    rewind_real_open_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_open,
                             rewind_trace_emit(rewind_open_opcode(oflag), path));
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    if (needs_mode) {
        return real_fn(path, oflag, mode);
    }
    return real_fn(path, oflag, 0);
}

__attribute__((visibility("default")))
int openat(int dirfd, const char *path, int oflag, ...) {
    mode_t mode = 0;
    bool needs_mode = rewind_open_needs_mode(oflag);
    if (needs_mode) {
        va_list ap;
        va_start(ap, oflag);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }

    rewind_real_openat_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_openat,
                             rewind_trace_emit(rewind_open_opcode(oflag), path));
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    if (needs_mode) {
        return real_fn(dirfd, path, oflag, mode);
    }
    return real_fn(dirfd, path, oflag, 0);
}

__attribute__((visibility("default")))
FILE *fopen(const char *path, const char *mode) {
    rewind_real_fopen_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_fopen,
                             rewind_trace_emit(REWIND_TRACE_OP_FOPEN, path));
    if (real_fn == NULL) {
        errno = ENOSYS;
        return NULL;
    }
    return real_fn(path, mode);
}

__attribute__((visibility("default")))
int stat(const char *path, struct stat *buf) {
    rewind_real_stat_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_stat,
                             rewind_trace_emit(REWIND_TRACE_OP_STAT, path));
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    return real_fn(path, buf);
}

__attribute__((visibility("default")))
int lstat(const char *path, struct stat *buf) {
    rewind_real_lstat_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_lstat,
                             rewind_trace_emit(REWIND_TRACE_OP_STAT, path));
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    return real_fn(path, buf);
}

__attribute__((visibility("default")))
int execve(const char *path, char *const argv[], char *const envp[]) {
    rewind_real_execve_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_execve,
                             rewind_trace_emit(REWIND_TRACE_OP_EXEC, path));
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    return real_fn(path, argv, envp);
}

__attribute__((visibility("default")))
int posix_spawn(pid_t *pid,
                const char *path,
                const posix_spawn_file_actions_t *file_actions,
                const posix_spawnattr_t *attrp,
                char *const argv[],
                char *const envp[]) {
    rewind_real_posix_spawn_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_posix_spawn,
                             rewind_trace_emit(REWIND_TRACE_OP_EXEC, path));
    if (real_fn == NULL) {
        return ENOSYS;
    }
    return real_fn(pid, path, file_actions, attrp, argv, envp);
}

__attribute__((visibility("default")))
int rename(const char *oldpath, const char *newpath) {
    rewind_real_rename_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_rename, {
        rewind_trace_emit(REWIND_TRACE_OP_RENAME, oldpath);
        rewind_trace_emit(REWIND_TRACE_OP_RENAME, newpath);
    });
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    return real_fn(oldpath, newpath);
}

__attribute__((visibility("default")))
int renameat(int olddirfd, const char *oldpath, int newdirfd, const char *newpath) {
    rewind_real_renameat_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_renameat, {
        rewind_trace_emit(REWIND_TRACE_OP_RENAME, oldpath);
        rewind_trace_emit(REWIND_TRACE_OP_RENAME, newpath);
    });
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    return real_fn(olddirfd, oldpath, newdirfd, newpath);
}

__attribute__((visibility("default")))
int close(int fd) {
    rewind_real_close_t real_fn = resolve_real_close();
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    int rc = -1;
    rewind_lock_trace_fd();
    pthread_cleanup_push(rewind_cleanup_unlock_trace_fd, NULL);
    (void)rewind_invalidate_trace_fd_if_matches(fd);
    rc = real_fn(fd);
    pthread_cleanup_pop(1);
    return rc;
}

__attribute__((visibility("default")))
int dup2(int oldfd, int newfd) {
    rewind_real_dup2_t real_fn = resolve_real_dup2();
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    int rc = -1;
    rewind_lock_trace_fd();
    pthread_cleanup_push(rewind_cleanup_unlock_trace_fd, NULL);
    int invalidated_fd = -1;
    if (oldfd != newfd) {
        invalidated_fd = rewind_invalidate_trace_fd_if_matches(newfd);
    }
    rc = real_fn(oldfd, newfd);
    if (rc < 0 && invalidated_fd >= 0) {
        int saved_errno = errno;
        rewind_maybe_restore_trace_fd(
            invalidated_fd, rewind_dup_error_leaves_fd_intact(saved_errno));
        errno = saved_errno;
    }
    pthread_cleanup_pop(1);
    return rc;
}

__attribute__((visibility("default")))
int dup3(int oldfd, int newfd, int flags) {
    rewind_real_dup3_t real_fn = resolve_real_dup3();
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    int rc = -1;
    rewind_lock_trace_fd();
    pthread_cleanup_push(rewind_cleanup_unlock_trace_fd, NULL);
    int invalidated_fd = -1;
    if (oldfd != newfd) {
        invalidated_fd = rewind_invalidate_trace_fd_if_matches(newfd);
    }
    rc = real_fn(oldfd, newfd, flags);
    if (rc < 0 && invalidated_fd >= 0) {
        int saved_errno = errno;
        rewind_maybe_restore_trace_fd(
            invalidated_fd, rewind_dup_error_leaves_fd_intact(saved_errno));
        errno = saved_errno;
    }
    pthread_cleanup_pop(1);
    return rc;
}

#if defined(__GLIBC__) && (__GLIBC__ > 2 || (__GLIBC__ == 2 && __GLIBC_MINOR__ >= 34))
__attribute__((visibility("default")))
int close_range(unsigned int first, unsigned int last, int flags) {
    rewind_real_close_range_t real_fn = resolve_real_close_range();
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    int rc = -1;
    rewind_lock_trace_fd();
    pthread_cleanup_push(rewind_cleanup_unlock_trace_fd, NULL);
    int invalidated_fd = rewind_invalidate_trace_fd_if_in_range(first, last, flags);
    rc = real_fn(first, last, flags);
    if (rc < 0 && invalidated_fd >= 0) {
        int saved_errno = errno;
        rewind_maybe_restore_trace_fd(
            invalidated_fd, rewind_close_range_error_leaves_fd_intact(saved_errno));
        errno = saved_errno;
    }
    pthread_cleanup_pop(1);
    return rc;
}
#endif

#endif
