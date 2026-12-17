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
#include <limits.h>
#include <pthread.h>
#include <sched.h>
#include <spawn.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>

#if defined(__linux__)
#include <dlfcn.h>
#endif

#include "rewind_trace_ring.h"

#define REWIND_DEDUP_SIZE 16384u
#define REWIND_DEDUP_MASK (REWIND_DEDUP_SIZE - 1u)
#define REWIND_DEDUP_MAX_PROBES 8u
#define REWIND_MAX_EVENT_SLOTS 44u

static _Thread_local int t_in_hook = 0;
static _Thread_local uint32_t t_trace_fd_writer_depth = 0u;

static _Atomic uint64_t g_dedup_table[REWIND_DEDUP_SIZE];
static _Atomic uint32_t g_cached_pid = 0;

typedef struct {
    _Atomic uintptr_t owner;
    _Atomic uint32_t depth;
} RewindReentrantLock;

static RewindReentrantLock g_init_lock = {0};
static _Atomic int g_init_state = 0;
static pthread_once_t g_atfork_once = PTHREAD_ONCE_INIT;

static RewindTraceRingHeader *g_shm_ring = NULL;
static uint32_t g_shm_slot_mask = 0;

static _Atomic int g_trace_fd = -1;
static _Atomic int g_trace_header_fd = -1;
static RewindReentrantLock g_trace_fd_lock = {0};
static _Atomic uint32_t g_trace_fd_writers = 0;
static _Atomic uint64_t g_file_seq = 0;
static _Atomic bool g_trace_sink_error = false;
static _Atomic bool g_file_sink_configured = false;
static bool g_dropped_during_fd_swap = false;
static char g_trace_file_path[4096] = {0};
static char g_trace_file_env_raw[4096] = {0};
static char g_trace_file_env_abs[4096] = {0};
static bool g_is_fork_child = false;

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
#if defined(__GLIBC__) && (!defined(_FILE_OFFSET_BITS) || _FILE_OFFSET_BITS != 64)
typedef int (*rewind_real_open64_t)(const char *, int, ...);
typedef int (*rewind_real_openat64_t)(int, const char *, int, ...);
typedef FILE *(*rewind_real_fopen64_t)(const char *, const char *);
typedef int (*rewind_real_stat64_t)(const char *, struct stat64 *);
typedef int (*rewind_real_lstat64_t)(const char *, struct stat64 *);
#endif
typedef int (*rewind_real_execve_t)(const char *, char *const[], char *const[]);
typedef int (*rewind_real_posix_spawn_t)(pid_t *, const char *,
                                         const posix_spawn_file_actions_t *,
                                         const posix_spawnattr_t *,
                                         char *const[], char *const[]);
typedef int (*rewind_real_posix_spawnp_t)(pid_t *, const char *,
                                          const posix_spawn_file_actions_t *,
                                          const posix_spawnattr_t *,
                                          char *const[], char *const[]);
typedef int (*rewind_real_spawn_fa_init_t)(posix_spawn_file_actions_t *);
typedef int (*rewind_real_spawn_fa_destroy_t)(posix_spawn_file_actions_t *);
typedef int (*rewind_real_spawn_fa_addopen_t)(posix_spawn_file_actions_t *, int,
                                              const char *, int, mode_t);
typedef int (*rewind_real_spawn_fa_adddup2_t)(posix_spawn_file_actions_t *, int, int);
typedef int (*rewind_real_spawn_fa_addclose_t)(posix_spawn_file_actions_t *, int);
#if defined(__GLIBC__) && (__GLIBC__ > 2 || (__GLIBC__ == 2 && __GLIBC_MINOR__ >= 29))
typedef int (*rewind_real_spawn_fa_addchdir_np_t)(posix_spawn_file_actions_t *, const char *);
typedef int (*rewind_real_spawn_fa_addfchdir_np_t)(posix_spawn_file_actions_t *, int);
#endif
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
#if defined(__GLIBC__) && (!defined(_FILE_OFFSET_BITS) || _FILE_OFFSET_BITS != 64)
REWIND_DEFINE_RESOLVER(rewind_real_open64_t, open64, "open64")
REWIND_DEFINE_RESOLVER(rewind_real_openat64_t, openat64, "openat64")
REWIND_DEFINE_RESOLVER(rewind_real_fopen64_t, fopen64, "fopen64")
REWIND_DEFINE_RESOLVER(rewind_real_stat64_t, stat64, "stat64")
REWIND_DEFINE_RESOLVER(rewind_real_lstat64_t, lstat64, "lstat64")
#endif
REWIND_DEFINE_RESOLVER(rewind_real_execve_t, execve, "execve")
REWIND_DEFINE_RESOLVER(rewind_real_posix_spawn_t, posix_spawn, "posix_spawn")
REWIND_DEFINE_RESOLVER(rewind_real_posix_spawnp_t, posix_spawnp, "posix_spawnp")
REWIND_DEFINE_RESOLVER(rewind_real_spawn_fa_init_t, posix_spawn_file_actions_init,
                       "posix_spawn_file_actions_init")
REWIND_DEFINE_RESOLVER(rewind_real_spawn_fa_destroy_t, posix_spawn_file_actions_destroy,
                       "posix_spawn_file_actions_destroy")
REWIND_DEFINE_RESOLVER(rewind_real_spawn_fa_addopen_t, posix_spawn_file_actions_addopen,
                       "posix_spawn_file_actions_addopen")
REWIND_DEFINE_RESOLVER(rewind_real_spawn_fa_adddup2_t, posix_spawn_file_actions_adddup2,
                       "posix_spawn_file_actions_adddup2")
REWIND_DEFINE_RESOLVER(rewind_real_spawn_fa_addclose_t, posix_spawn_file_actions_addclose,
                       "posix_spawn_file_actions_addclose")
#if defined(__GLIBC__) && (__GLIBC__ > 2 || (__GLIBC__ == 2 && __GLIBC_MINOR__ >= 29))
REWIND_DEFINE_RESOLVER(rewind_real_spawn_fa_addchdir_np_t,
                       posix_spawn_file_actions_addchdir_np,
                       "posix_spawn_file_actions_addchdir_np")
REWIND_DEFINE_RESOLVER(rewind_real_spawn_fa_addfchdir_np_t,
                       posix_spawn_file_actions_addfchdir_np,
                       "posix_spawn_file_actions_addfchdir_np")
#endif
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

static int rewind_move_to_high_fd_cloexec(int fd) {
    if (fd < 0) {
        return fd;
    }
#ifdef F_DUPFD_CLOEXEC
    int high_fd = fcntl(fd, F_DUPFD_CLOEXEC, 100);
    if (high_fd >= 0) {
        (void)rewind_raw_close(fd);
        return high_fd;
    }
#endif
    return fd;
}

static int rewind_dup_header_fd(int hfd) {
    if (hfd < 0) {
        return -1;
    }
#ifdef F_DUPFD_CLOEXEC
    int high_fd = fcntl(hfd, F_DUPFD_CLOEXEC, 100);
    if (high_fd >= 0) {
        return high_fd;
    }
#endif
    int dup_fd = dup(hfd);
    if (dup_fd >= 0) {
        int flags = fcntl(dup_fd, F_GETFD);
        if (flags >= 0) {
            (void)fcntl(dup_fd, F_SETFD, flags | FD_CLOEXEC);
        }
    }
    return dup_fd;
}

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
    uint32_t self_depth = t_trace_fd_writer_depth;
    while (atomic_load_explicit(&g_trace_fd_writers, memory_order_seq_cst) > self_depth) {
        sched_yield();
    }
    errno = saved_errno;
    return target_fd;
}

static bool rewind_dup_error_leaves_fd_intact(int err) {
    return err == EBADF || err == EINVAL || err == EMFILE || err == ENOMEM;
}

static void rewind_maybe_restore_trace_fd(int invalidated_fd,
                                          bool fd_definitely_intact) {
    if (invalidated_fd < 0 || !fd_definitely_intact) {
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

static bool rewind_dedup_contains(uint64_t h) {
    uint32_t base = (uint32_t)(h & REWIND_DEDUP_MASK);

    for (uint32_t i = 0; i < REWIND_DEDUP_MAX_PROBES; i++) {
        uint32_t idx = (base + i) & REWIND_DEDUP_MASK;
        uint64_t cur = atomic_load_explicit(&g_dedup_table[idx], memory_order_relaxed);
        if (cur == h) {
            return true;
        }
        if (cur == 0u) {
            return false;
        }
    }
    return false;
}

static void rewind_dedup_insert(uint64_t h) {
    uint32_t base = (uint32_t)(h & REWIND_DEDUP_MASK);

    for (uint32_t i = 0; i < REWIND_DEDUP_MAX_PROBES; i++) {
        uint32_t idx = (base + i) & REWIND_DEDUP_MASK;
        uint64_t cur = atomic_load_explicit(&g_dedup_table[idx], memory_order_relaxed);
        if (cur == h) {
            return;
        }
        if (cur == 0u) {
            uint64_t expected = 0u;
            if (atomic_compare_exchange_strong_explicit(
                    &g_dedup_table[idx], &expected, h, memory_order_relaxed,
                    memory_order_relaxed)) {
                return;
            }
            if (expected == h) {
                return;
            }
        }
    }

    atomic_store_explicit(&g_dedup_table[base], h, memory_order_relaxed);
}

static uintptr_t rewind_thread_token(void) {
    uintptr_t tok = (uintptr_t)pthread_self();
    return tok == 0u ? (uintptr_t)1u : tok;
}

static void rewind_reentrant_lock(RewindReentrantLock *lock) {
    uintptr_t self = rewind_thread_token();
    if (atomic_load_explicit(&lock->owner, memory_order_relaxed) == self) {
        uint32_t d = atomic_load_explicit(&lock->depth, memory_order_relaxed);
        atomic_store_explicit(&lock->depth, d + 1u, memory_order_relaxed);
        atomic_signal_fence(memory_order_seq_cst);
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
    atomic_signal_fence(memory_order_seq_cst);
}

static void rewind_reentrant_unlock(RewindReentrantLock *lock) {
    uintptr_t self = rewind_thread_token();
    if (atomic_load_explicit(&lock->owner, memory_order_relaxed) != self) {
        return;
    }
    uint32_t d = atomic_load_explicit(&lock->depth, memory_order_relaxed);
    if (d > 0u) {
        atomic_store_explicit(&lock->depth, d - 1u, memory_order_relaxed);
        atomic_signal_fence(memory_order_seq_cst);
        return;
    }
    atomic_signal_fence(memory_order_seq_cst);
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

static RewindReentrantLock g_spawn_lock = {0};

static void rewind_lock_spawn(void) {
    rewind_reentrant_lock(&g_spawn_lock);
}

static void rewind_unlock_spawn(void) {
    rewind_reentrant_unlock(&g_spawn_lock);
}

static void rewind_atfork_prepare(void) {
    rewind_lock_init();
    rewind_lock_trace_fd();
    rewind_lock_spawn();
}

static void rewind_atfork_parent(void) {
    rewind_unlock_spawn();
    rewind_unlock_trace_fd();
    rewind_unlock_init();
}

static void rewind_atfork_child(void) {
    g_is_fork_child = true;
    atomic_store_explicit(&g_cached_pid, 0u, memory_order_relaxed);
    for (uint32_t i = 0; i < REWIND_DEDUP_SIZE; i++) {
        atomic_store_explicit(&g_dedup_table[i], 0u, memory_order_relaxed);
    }
    int trace_fd = atomic_exchange_explicit(&g_trace_fd, -1, memory_order_acq_rel);
    int header_fd = atomic_exchange_explicit(&g_trace_header_fd, -1, memory_order_acq_rel);
    atomic_store_explicit(&g_trace_fd_writers, 0u, memory_order_relaxed);
    t_trace_fd_writer_depth = 0u;
    t_in_hook = 0;
    if (trace_fd >= 0) {
        rewind_raw_close(trace_fd);
    }
    if (header_fd >= 0) {
        rewind_raw_close(header_fd);
    }
    if (g_shm_ring == NULL) {
        atomic_store_explicit(&g_trace_sink_error, false, memory_order_release);
        atomic_store_explicit(&g_file_sink_configured, false, memory_order_release);
        g_dropped_during_fd_swap = false;
        g_trace_file_path[0] = '\0';
        atomic_store_explicit(&g_file_seq, 0u, memory_order_relaxed);
        atomic_store_explicit(&g_init_state, 0, memory_order_release);
    }
    rewind_unlock_spawn();
    rewind_unlock_trace_fd();
    rewind_unlock_init();
}

static void rewind_register_atfork(void) {
    pthread_atfork(rewind_atfork_prepare, rewind_atfork_parent, rewind_atfork_child);
}

static uint32_t rewind_parse_slot_count(void) {
    const char *env = getenv(REWIND_TRACE_ENV_SLOTS);
    if (env == NULL || env[0] < '0' || env[0] > '9') {
        return REWIND_TRACE_DEFAULT_SLOTS;
    }
    char *end = NULL;
    errno = 0;
    unsigned long val = strtoul(env, &end, 10);
    if (errno != 0 || end == env || *end != '\0') {
        return REWIND_TRACE_DEFAULT_SLOTS;
    }
    if (val < (unsigned long)REWIND_TRACE_MIN_SLOTS ||
        val > (unsigned long)REWIND_TRACE_MAX_SLOTS ||
        (val & (val - 1ul)) != 0ul) {
        return REWIND_TRACE_DEFAULT_SLOTS;
    }
    return (uint32_t)val;
}

static void rewind_shm_backoff(uint32_t iter) {
    if (iter < 64u) {
        sched_yield();
    } else {
        struct timespec ts = {0, 1000000L};
        (void)nanosleep(&ts, NULL);
    }
}

static bool rewind_validate_shm_header(const RewindTraceRingHeader *hdr,
                                       size_t available_bytes,
                                       uint32_t *out_slots) {
    if (hdr == NULL || available_bytes < sizeof(RewindTraceRingHeader)) {
        return false;
    }
    if (memcmp(hdr->magic, REWIND_TRACE_MAGIC, REWIND_TRACE_MAGIC_LEN) != 0) {
        return false;
    }
    if (hdr->version != REWIND_TRACE_VERSION ||
        hdr->slot_size != REWIND_TRACE_SLOT_SIZE) {
        return false;
    }
    uint32_t slots = hdr->slot_count;
    if (slots < REWIND_TRACE_MIN_SLOTS || slots > REWIND_TRACE_MAX_SLOTS ||
        (slots & (slots - 1u)) != 0u) {
        return false;
    }
    if ((size_t)slots > (SIZE_MAX - sizeof(RewindTraceRingHeader)) / sizeof(RewindTraceSlot)) {
        return false;
    }
    if (rewind_trace_ring_byte_size(slots) > available_bytes) {
        return false;
    }
    if (out_slots != NULL) {
        *out_slots = slots;
    }
    return true;
}

static bool rewind_shm_magic_ready(const RewindTraceRingHeader *hdr) {
    return __atomic_load_n(&hdr->magic[0], __ATOMIC_ACQUIRE) ==
               (uint8_t)REWIND_TRACE_MAGIC[0] &&
           memcmp(hdr->magic, REWIND_TRACE_MAGIC, REWIND_TRACE_MAGIC_LEN) == 0;
}

static bool rewind_init_shm(void) {
    const char *shm_name = getenv(REWIND_TRACE_ENV_SHM);
    if (shm_name == NULL || shm_name[0] == '\0') {
        return false;
    }

    uint32_t slot_count = rewind_parse_slot_count();
    size_t expected_size = rewind_trace_ring_byte_size(slot_count);

    for (uint32_t attempt = 0; attempt < 4u; attempt++) {
        int fd = shm_open(shm_name, O_RDWR | O_CREAT | O_EXCL, 0600);
        if (fd >= 0) {
            if (ftruncate(fd, (off_t)expected_size) != 0) {
                rewind_raw_close(fd);
                (void)shm_unlink(shm_name);
                return false;
            }
            void *addr = mmap(NULL, expected_size, PROT_READ | PROT_WRITE,
                              MAP_SHARED, fd, 0);
            rewind_raw_close(fd);
            if (addr == MAP_FAILED) {
                (void)shm_unlink(shm_name);
                return false;
            }

            RewindTraceRingHeader *hdr = (RewindTraceRingHeader *)addr;
            hdr->version = REWIND_TRACE_VERSION;
            hdr->slot_size = REWIND_TRACE_SLOT_SIZE;
            hdr->slot_count = slot_count;
            hdr->flags = 0u;
            atomic_store_explicit(&hdr->head, 0u, memory_order_relaxed);
            atomic_store_explicit(&hdr->dropped, 0u, memory_order_relaxed);
            atomic_store_explicit(&hdr->written, 0u, memory_order_relaxed);
            memset(hdr->reserved, 0, sizeof(hdr->reserved));
            memcpy(&hdr->magic[1], &REWIND_TRACE_MAGIC[1], REWIND_TRACE_MAGIC_LEN - 1u);
            atomic_thread_fence(memory_order_release);
            __atomic_store_n(&hdr->magic[0], (uint8_t)REWIND_TRACE_MAGIC[0],
                             __ATOMIC_RELEASE);

            g_shm_ring = hdr;
            g_shm_slot_mask = slot_count - 1u;
            return true;
        }

        if (errno != EEXIST) {
            return false;
        }

        fd = shm_open(shm_name, O_RDWR, 0600);
        if (fd < 0) {
            if (errno == ENOENT) {
                continue;
            }
            return false;
        }

        struct stat st;
        bool sized = false;
        for (uint32_t wait_iter = 0; wait_iter < 320u; wait_iter++) {
            if (fstat(fd, &st) != 0) {
                break;
            }
            if (st.st_size >= (off_t)sizeof(RewindTraceRingHeader)) {
                sized = true;
                break;
            }
            rewind_shm_backoff(wait_iter);
        }
        if (!sized) {
            rewind_raw_close(fd);
            return false;
        }

        RewindTraceRingHeader *hdr_map = (RewindTraceRingHeader *)mmap(
            NULL, sizeof(RewindTraceRingHeader), PROT_READ, MAP_SHARED, fd, 0);
        if (hdr_map == MAP_FAILED) {
            rewind_raw_close(fd);
            return false;
        }

        bool ready = false;
        for (uint32_t wait_iter = 0; wait_iter < 320u; wait_iter++) {
            if (rewind_shm_magic_ready(hdr_map)) {
                ready = true;
                break;
            }
            rewind_shm_backoff(wait_iter);
        }

        uint32_t active_slots = 0u;
        bool valid = ready &&
                     fstat(fd, &st) == 0 &&
                     st.st_size >= (off_t)sizeof(RewindTraceRingHeader) &&
                     rewind_validate_shm_header(hdr_map, (size_t)st.st_size,
                                                &active_slots);
        (void)munmap(hdr_map, sizeof(RewindTraceRingHeader));
        if (!valid) {
            rewind_raw_close(fd);
            return false;
        }

        size_t ring_bytes = rewind_trace_ring_byte_size(active_slots);
        void *addr = mmap(NULL, ring_bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        rewind_raw_close(fd);
        if (addr == MAP_FAILED) {
            return false;
        }

        RewindTraceRingHeader *hdr = (RewindTraceRingHeader *)addr;
        uint32_t rechecked_slots = 0u;
        if (!rewind_shm_magic_ready(hdr) ||
            !rewind_validate_shm_header(hdr, ring_bytes, &rechecked_slots) ||
            rechecked_slots != active_slots) {
            (void)munmap(addr, ring_bytes);
            return false;
        }

        g_shm_ring = hdr;
        g_shm_slot_mask = active_slots - 1u;
        return true;
    }

    return false;
}

typedef enum {
    REWIND_WRITE_OK = 0,
    REWIND_WRITE_FD_INVALIDATED = 1,
    REWIND_WRITE_ERROR = 2
} RewindWriteStatus;

static RewindWriteStatus rewind_write_all_fd(int fd,
                                             const void *buf,
                                             size_t len,
                                             bool check_trace_fd,
                                             size_t *bytes_written_out) {
    const uint8_t *p = (const uint8_t *)buf;
    size_t off = 0;
    uint32_t zero_writes = 0u;
    while (off < len) {
        if (check_trace_fd &&
            atomic_load_explicit(&g_trace_fd, memory_order_acquire) != fd) {
            if (bytes_written_out != NULL) {
                *bytes_written_out = off;
            }
            return REWIND_WRITE_FD_INVALIDATED;
        }
        ssize_t n = write(fd, p + off, len - off);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            if (bytes_written_out != NULL) {
                *bytes_written_out = off;
            }
            return REWIND_WRITE_ERROR;
        }
        if (n == 0) {
            zero_writes++;
            if (zero_writes >= 16u) {
                if (bytes_written_out != NULL) {
                    *bytes_written_out = off;
                }
                return REWIND_WRITE_ERROR;
            }
            continue;
        }
        zero_writes = 0u;
        off += (size_t)n;
    }
    if (bytes_written_out != NULL) {
        *bytes_written_out = off;
    }
    return REWIND_WRITE_OK;
}

static bool rewind_pread_exact(int fd, void *buf, size_t len, off_t offset) {
    uint8_t *p = (uint8_t *)buf;
    size_t off = 0;
    while (off < len) {
        ssize_t n = pread(fd, p + off, len - off, offset + (off_t)off);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return false;
        }
        if (n == 0) {
            return false;
        }
        off += (size_t)n;
    }
    return true;
}

static bool rewind_pwrite_exact(int fd, const void *buf, size_t len, off_t offset) {
    const uint8_t *p = (const uint8_t *)buf;
    size_t off = 0;
    while (off < len) {
        ssize_t n = pwrite(fd, p + off, len - off, offset + (off_t)off);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) {
                continue;
            }
            return false;
        }
        off += (size_t)n;
    }
    return true;
}

static void rewind_patch_file_header_flags_fd(int hfd, uint32_t add_flags) {
    if (hfd < 0) {
        return;
    }
    int prev_in_hook = t_in_hook;
    t_in_hook = 1;
    RewindTraceRingHeader hdr;
    if (rewind_pread_exact(hfd, &hdr, sizeof(hdr), 0) &&
        memcmp(hdr.magic, REWIND_TRACE_MAGIC, REWIND_TRACE_MAGIC_LEN) == 0) {
        uint32_t new_flags = hdr.flags | add_flags;
        (void)rewind_pwrite_exact(
            hfd, &new_flags, sizeof(new_flags),
            (off_t)offsetof(RewindTraceRingHeader, flags));
    }
    t_in_hook = prev_in_hook;
}

static void rewind_patch_file_header_flags_locked(uint32_t add_flags) {
    int saved_errno = errno;
    int hfd = atomic_exchange_explicit(&g_trace_header_fd, -1, memory_order_acq_rel);
    if (hfd >= 0) {
        rewind_patch_file_header_flags_fd(hfd, add_flags);
        (void)rewind_raw_close(hfd);
        errno = saved_errno;
        return;
    }
    if (g_trace_file_path[0] == '\0') {
        errno = saved_errno;
        return;
    }
    int prev_in_hook = t_in_hook;
    t_in_hook = 1;
    hfd = rewind_raw_open(g_trace_file_path, O_RDWR | O_CLOEXEC, 0);
    if (hfd >= 0) {
        rewind_patch_file_header_flags_fd(hfd, add_flags);
        (void)rewind_raw_close(hfd);
    }
    t_in_hook = prev_in_hook;
    errno = saved_errno;
}

static bool rewind_prepatch_header_incomplete_fd(int hfd,
                                                 uint32_t *orig_flags_out,
                                                 bool *did_patch_out) {
    *did_patch_out = false;
    if (hfd < 0) {
        return false;
    }
    int prev_in_hook = t_in_hook;
    t_in_hook = 1;
    RewindTraceRingHeader hdr;
    bool ok = false;
    if (rewind_pread_exact(hfd, &hdr, sizeof(hdr), 0) &&
        memcmp(hdr.magic, REWIND_TRACE_MAGIC, REWIND_TRACE_MAGIC_LEN) == 0) {
        *orig_flags_out = hdr.flags;
        if ((hdr.flags & REWIND_TRACE_HDR_FLAG_INCOMPLETE) == 0u) {
            uint32_t new_flags = hdr.flags | REWIND_TRACE_HDR_FLAG_INCOMPLETE;
            ok = rewind_pwrite_exact(
                hfd, &new_flags, sizeof(new_flags),
                (off_t)offsetof(RewindTraceRingHeader, flags));
            *did_patch_out = ok;
        } else {
            ok = true;
        }
    }
    t_in_hook = prev_in_hook;
    return ok;
}

static void rewind_restore_header_flags_fd(int hfd, uint32_t orig_flags) {
    if (hfd < 0) {
        return;
    }
    int prev_in_hook = t_in_hook;
    t_in_hook = 1;
    (void)rewind_pwrite_exact(
        hfd, &orig_flags, sizeof(orig_flags),
        (off_t)offsetof(RewindTraceRingHeader, flags));
    t_in_hook = prev_in_hook;
}

static void rewind_disable_file_sink_locked(void) {
    atomic_store_explicit(&g_trace_sink_error, true, memory_order_release);
    atomic_store_explicit(&g_file_sink_configured, false, memory_order_release);
    g_dropped_during_fd_swap = false;
    int fd = atomic_exchange_explicit(&g_trace_fd, -1, memory_order_acq_rel);
    if (fd >= 0) {
        uint32_t self_depth = t_trace_fd_writer_depth;
        while (atomic_load_explicit(&g_trace_fd_writers, memory_order_seq_cst) > self_depth) {
            sched_yield();
        }
        (void)rewind_raw_close(fd);
    }
}

static void rewind_mark_file_sink_error_locked(void) {
    rewind_disable_file_sink_locked();
    rewind_patch_file_header_flags_locked(
        REWIND_TRACE_HDR_FLAG_INCOMPLETE | REWIND_TRACE_HDR_FLAG_SINK_ERROR);
}

static void rewind_mark_file_sink_incomplete_locked(void) {
    rewind_disable_file_sink_locked();
    rewind_patch_file_header_flags_locked(REWIND_TRACE_HDR_FLAG_INCOMPLETE);
}

static void rewind_handle_trace_fd_invalidation_locked(int invalidated_fd,
                                                       int rc,
                                                       bool fd_definitely_intact) {
    if (invalidated_fd < 0) {
        return;
    }
    int saved_errno = errno;
    bool dropped_during_swap = g_dropped_during_fd_swap;
    g_dropped_during_fd_swap = false;
    if (rc >= 0 || dropped_during_swap) {
        rewind_mark_file_sink_incomplete_locked();
        if (rc < 0 && fd_definitely_intact && fcntl(invalidated_fd, F_GETFD) >= 0) {
            (void)rewind_raw_close(invalidated_fd);
        }
    } else if (fd_definitely_intact) {
        rewind_maybe_restore_trace_fd(invalidated_fd, true);
        if (atomic_load_explicit(&g_trace_fd, memory_order_acquire) != invalidated_fd) {
            rewind_mark_file_sink_incomplete_locked();
        }
    } else {
        rewind_mark_file_sink_incomplete_locked();
    }
    errno = saved_errno;
}

typedef struct {
    int invalidated_trace_fd;
    int target_header_fd;
    int backup_header_fd;
    uint32_t orig_header_flags;
    bool pre_patched_header;
} RewindFdGuard;

static void rewind_init_fd_guard(RewindFdGuard *guard) {
    guard->invalidated_trace_fd = -1;
    guard->target_header_fd = -1;
    guard->backup_header_fd = -1;
    guard->orig_header_flags = 0u;
    guard->pre_patched_header = false;
}

static void rewind_prepare_single_fd_op_locked(int target_fd, RewindFdGuard *guard) {
    rewind_init_fd_guard(guard);
    guard->invalidated_trace_fd = rewind_invalidate_trace_fd_if_matches(target_fd);
    if (target_fd < 0) {
        return;
    }
    int hfd = atomic_load_explicit(&g_trace_header_fd, memory_order_acquire);
    if (hfd >= 0 && target_fd == hfd) {
        int saved_errno = errno;
        guard->target_header_fd = hfd;
        int backup = rewind_dup_header_fd(hfd);
        if (backup >= 0) {
            guard->backup_header_fd = backup;
        } else {
            (void)rewind_prepatch_header_incomplete_fd(
                hfd, &guard->orig_header_flags, &guard->pre_patched_header);
        }
        errno = saved_errno;
    }
}

static void rewind_finish_single_fd_op_locked(const RewindFdGuard *guard,
                                              int rc,
                                              bool fd_definitely_intact) {
    if (guard->invalidated_trace_fd >= 0) {
        rewind_handle_trace_fd_invalidation_locked(
            guard->invalidated_trace_fd, rc, fd_definitely_intact);
    }
    if (guard->target_header_fd >= 0) {
        int saved_errno = errno;
        bool intact = rc < 0 && fd_definitely_intact &&
                      fcntl(guard->target_header_fd, F_GETFD) >= 0;
        if (intact) {
            if (guard->backup_header_fd >= 0) {
                (void)rewind_raw_close(guard->backup_header_fd);
            } else if (guard->pre_patched_header) {
                rewind_restore_header_flags_fd(
                    guard->target_header_fd, guard->orig_header_flags);
            }
        } else if (guard->backup_header_fd >= 0) {
            int expected = guard->target_header_fd;
            if (!atomic_compare_exchange_strong_explicit(
                    &g_trace_header_fd, &expected, guard->backup_header_fd,
                    memory_order_acq_rel, memory_order_relaxed)) {
                (void)rewind_raw_close(guard->backup_header_fd);
            }
        } else {
            int expected = guard->target_header_fd;
            (void)atomic_compare_exchange_strong_explicit(
                &g_trace_header_fd, &expected, -1,
                memory_order_acq_rel, memory_order_relaxed);
            rewind_disable_file_sink_locked();
        }
        errno = saved_errno;
    }
}

static int rewind_close_impl(int fd, int (*close_fn)(int)) {
    int rc = -1;
    rewind_lock_trace_fd();
    pthread_cleanup_push(rewind_cleanup_unlock_trace_fd, NULL);
    RewindFdGuard guard;
    rewind_prepare_single_fd_op_locked(fd, &guard);
    rc = close_fn(fd);
    /* Linux (and POSIX/XNU) close() can release fd before returning a delayed
     * error (e.g. EIO/EINTR/ENOSPC), so never treat fd as intact on close()
     * failure based solely on F_GETFD. */
    rewind_finish_single_fd_op_locked(&guard, rc, false);
    pthread_cleanup_pop(1);
    return rc;
}

#if defined(__linux__) && defined(__GLIBC__) && \
    (__GLIBC__ > 2 || (__GLIBC__ == 2 && __GLIBC_MINOR__ >= 34))
typedef struct {
    int invalidated_trace_fd;
    int header_fd;
    uint32_t orig_header_flags;
    bool pre_patched_header;
    bool trace_in_range;
    bool header_in_range;
} RewindRangeFdGuard;

static void rewind_prepare_range_fd_op_locked(unsigned int first,
                                              unsigned int last,
                                              int flags,
                                              RewindRangeFdGuard *guard) {
    guard->invalidated_trace_fd = -1;
    guard->header_fd = -1;
    guard->orig_header_flags = 0u;
    guard->pre_patched_header = false;
    guard->trace_in_range = false;
    guard->header_in_range = false;
#ifdef CLOSE_RANGE_CLOEXEC
    const unsigned int cloexec_flag = (unsigned int)CLOSE_RANGE_CLOEXEC;
#else
    const unsigned int cloexec_flag = (1U << 2);
#endif
    if (((unsigned int)flags & cloexec_flag) != 0u || first > last) {
        return;
    }
    int saved_errno = errno;
    int tfd = atomic_load_explicit(&g_trace_fd, memory_order_acquire);
    int hfd = atomic_load_explicit(&g_trace_header_fd, memory_order_acquire);
    bool t_in = (tfd >= 0 && (unsigned int)tfd >= first && (unsigned int)tfd <= last);
    bool h_in = (hfd >= 0 && (unsigned int)hfd >= first && (unsigned int)hfd <= last);
    if (t_in || h_in) {
        if (tfd >= 0) {
            guard->invalidated_trace_fd = rewind_invalidate_trace_fd_if_matches(tfd);
        }
        guard->trace_in_range = t_in;
        if (h_in) {
            guard->header_fd = hfd;
            guard->header_in_range = true;
            (void)rewind_prepatch_header_incomplete_fd(
                hfd, &guard->orig_header_flags, &guard->pre_patched_header);
        }
    }
    errno = saved_errno;
}

static void rewind_finish_range_fd_op_locked(const RewindRangeFdGuard *guard,
                                             int rc,
                                             bool fd_definitely_intact) {
    int saved_errno = errno;
    if (!guard->header_in_range) {
        if (guard->invalidated_trace_fd >= 0) {
            rewind_handle_trace_fd_invalidation_locked(
                guard->invalidated_trace_fd, rc, fd_definitely_intact);
        }
        errno = saved_errno;
        return;
    }
    bool intact = rc < 0 && fd_definitely_intact &&
                  fcntl(guard->header_fd, F_GETFD) >= 0;
    if (intact) {
        bool dropped_during_swap = g_dropped_during_fd_swap;
        g_dropped_during_fd_swap = false;
        if (dropped_during_swap) {
            rewind_mark_file_sink_incomplete_locked();
            if (guard->invalidated_trace_fd >= 0 &&
                fcntl(guard->invalidated_trace_fd, F_GETFD) >= 0) {
                (void)rewind_raw_close(guard->invalidated_trace_fd);
            }
        } else {
            if (guard->pre_patched_header) {
                rewind_restore_header_flags_fd(
                    guard->header_fd, guard->orig_header_flags);
            }
            if (guard->invalidated_trace_fd >= 0) {
                rewind_maybe_restore_trace_fd(guard->invalidated_trace_fd, true);
            }
        }
    } else {
        int expected = guard->header_fd;
        (void)atomic_compare_exchange_strong_explicit(
            &g_trace_header_fd, &expected, -1,
            memory_order_acq_rel, memory_order_relaxed);
        rewind_disable_file_sink_locked();
        if (guard->invalidated_trace_fd >= 0 && !guard->trace_in_range) {
            (void)rewind_raw_close(guard->invalidated_trace_fd);
        }
    }
    errno = saved_errno;
}
#endif

static bool rewind_join_dir_path_internal(const char *dir_buf,
                                          const char *path,
                                          char *buf,
                                          size_t buf_cap,
                                          bool allow_truncation);

static bool rewind_absolutize_trace_env(const char *file_env,
                                        char *out_buf,
                                        size_t out_cap) {
    if (file_env == NULL || file_env[0] == '\0' || out_buf == NULL || out_cap < 2u) {
        return false;
    }

    int saved_errno = errno;
    char abs_buf[4096];
    if (file_env[0] == '/') {
        size_t len = strnlen(file_env, sizeof(abs_buf));
        if (len == 0u || len >= sizeof(abs_buf)) {
            errno = saved_errno;
            return false;
        }
        memcpy(abs_buf, file_env, len + 1u);
    } else {
        char cwd_buf[4096];
        if (getcwd(cwd_buf, sizeof(cwd_buf)) == NULL || cwd_buf[0] != '/') {
            errno = saved_errno;
            return false;
        }
        if (!rewind_join_dir_path_internal(cwd_buf, file_env, abs_buf,
                                           sizeof(abs_buf), false)) {
            errno = saved_errno;
            return false;
        }
    }

    size_t abs_len = strlen(abs_buf);
    while (abs_len > 1u && abs_buf[abs_len - 1u] == '/') {
        abs_len--;
        abs_buf[abs_len] = '\0';
    }

    bool resolved = false;
    char rp[PATH_MAX > 4096 ? PATH_MAX : 4096];
    if (realpath(abs_buf, rp) != NULL && rp[0] == '/') {
        size_t rlen = strnlen(rp, out_cap);
        if (rlen > 0u && rlen < out_cap) {
            memcpy(out_buf, rp, rlen + 1u);
            resolved = true;
        }
    } else {
        const char *slash = strrchr(abs_buf, '/');
        if (slash != NULL) {
            size_t plen = (size_t)(slash - abs_buf);
            const char *leaf = slash + 1;
            if (leaf[0] != '\0' && strcmp(leaf, ".") != 0 && strcmp(leaf, "..") != 0) {
                char parent_buf[4096];
                if (plen == 0u) {
                    parent_buf[0] = '/';
                    parent_buf[1] = '\0';
                } else if (plen < sizeof(parent_buf)) {
                    memcpy(parent_buf, abs_buf, plen);
                    parent_buf[plen] = '\0';
                } else {
                    parent_buf[0] = '\0';
                }
                if (parent_buf[0] != '\0' && realpath(parent_buf, rp) != NULL && rp[0] == '/') {
                    resolved = rewind_join_dir_path_internal(rp, leaf, out_buf, out_cap, false);
                }
            }
        }
    }

    if (!resolved) {
        if (abs_len == 0u || abs_len >= out_cap) {
            errno = saved_errno;
            return false;
        }
        memcpy(out_buf, abs_buf, abs_len + 1u);
    }

    errno = saved_errno;
    return true;
}

static bool rewind_cache_and_update_trace_file_env(const char *file_env) {
    if (file_env == NULL || file_env[0] == '\0') {
        return false;
    }
    char resolved_buf[4096];
    if (!rewind_absolutize_trace_env(file_env, resolved_buf, sizeof(resolved_buf))) {
        return false;
    }
    size_t raw_len = strnlen(file_env, sizeof(g_trace_file_env_raw));
    if (raw_len < sizeof(g_trace_file_env_raw)) {
        memcpy(g_trace_file_env_raw, file_env, raw_len + 1u);
    } else {
        g_trace_file_env_raw[0] = '\0';
    }
    size_t abs_len = strlen(resolved_buf);
    if (abs_len >= sizeof(g_trace_file_env_abs)) {
        return false;
    }
    memcpy(g_trace_file_env_abs, resolved_buf, abs_len + 1u);
    if (!g_is_fork_child && strcmp(file_env, g_trace_file_env_abs) != 0) {
        int saved_errno = errno;
        (void)setenv(REWIND_TRACE_ENV_FILE, g_trace_file_env_abs, 1);
        errno = saved_errno;
    }
    return true;
}

static bool rewind_init_file(void) {
    const char *file_env = getenv(REWIND_TRACE_ENV_FILE);
    const char *resolved_file_env = NULL;

    if (file_env == NULL || file_env[0] == '\0') {
        if (g_is_fork_child && g_trace_file_env_abs[0] != '\0') {
            resolved_file_env = g_trace_file_env_abs;
        } else {
            return false;
        }
    } else if (g_trace_file_env_abs[0] != '\0' &&
               (strcmp(file_env, g_trace_file_env_abs) == 0 ||
                (g_trace_file_env_raw[0] != '\0' &&
                 strcmp(file_env, g_trace_file_env_raw) == 0))) {
        resolved_file_env = g_trace_file_env_abs;
    } else {
        int prev_in_hook = t_in_hook;
        t_in_hook = 1;
        bool cached = rewind_cache_and_update_trace_file_env(file_env);
        t_in_hook = prev_in_hook;
        if (!cached) {
            atomic_store_explicit(&g_trace_sink_error, true, memory_order_release);
            return false;
        }
        resolved_file_env = g_trace_file_env_abs;
    }

    uint32_t pid = rewind_get_pid();
    char path_buf[4096];
    struct stat st;
    int n;

    if (rewind_raw_stat(resolved_file_env, &st) == 0 && S_ISDIR(st.st_mode)) {
        size_t dir_len = strlen(resolved_file_env);
        while (dir_len > 1u && resolved_file_env[dir_len - 1u] == '/') {
            dir_len--;
        }
        if (dir_len == 1u && resolved_file_env[0] == '/') {
            n = snprintf(path_buf, sizeof(path_buf), "/rewind-trace.%u.bin", pid);
        } else {
            n = snprintf(path_buf, sizeof(path_buf), "%.*s/rewind-trace.%u.bin",
                         (int)dir_len, resolved_file_env, pid);
        }
    } else {
        n = snprintf(path_buf, sizeof(path_buf), "%s.%u", resolved_file_env, pid);
    }

    if (n <= 0 || (size_t)n >= sizeof(path_buf)) {
        return false;
    }

    rewind_lock_trace_fd();
    int fd = -1;
    int hfd = -1;
    for (int attempt = 0; attempt < 2; attempt++) {
        fd = rewind_raw_open(path_buf, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
        if (fd < 0) {
            break;
        }
        hfd = rewind_raw_open(path_buf, O_RDWR | O_CLOEXEC, 0);
        if (hfd < 0) {
            int open_err = errno;
            (void)rewind_raw_close(fd);
            fd = -1;
            if (open_err == ENOENT) {
                continue;
            }
            break;
        }
        struct stat hst;
        if (fstat(fd, &st) != 0 || fstat(hfd, &hst) != 0) {
            (void)rewind_raw_close(hfd);
            (void)rewind_raw_close(fd);
            fd = -1;
            hfd = -1;
            break;
        }
        if (st.st_dev != hst.st_dev || st.st_ino != hst.st_ino) {
            (void)rewind_raw_close(hfd);
            (void)rewind_raw_close(fd);
            fd = -1;
            hfd = -1;
            continue;
        }
        break;
    }

    if (fd < 0 || hfd < 0) {
        if (hfd >= 0) {
            (void)rewind_raw_close(hfd);
        }
        if (fd >= 0) {
            (void)rewind_raw_close(fd);
        }
        atomic_store_explicit(&g_trace_sink_error, true, memory_order_release);
        rewind_unlock_trace_fd();
        return false;
    }

    fd = rewind_move_to_high_fd_cloexec(fd);
    hfd = rewind_move_to_high_fd_cloexec(hfd);

    if (st.st_size == 0) {
        RewindTraceRingHeader hdr;
        memset(&hdr, 0, sizeof(hdr));
        memcpy(hdr.magic, REWIND_TRACE_MAGIC, REWIND_TRACE_MAGIC_LEN);
        hdr.version = REWIND_TRACE_VERSION;
        hdr.slot_size = REWIND_TRACE_SLOT_SIZE;
        hdr.slot_count = 0u;
        if (rewind_write_all_fd(fd, &hdr, sizeof(hdr), false, NULL) != REWIND_WRITE_OK) {
            (void)rewind_raw_close(hfd);
            (void)rewind_raw_close(fd);
            atomic_store_explicit(&g_trace_sink_error, true, memory_order_release);
            rewind_unlock_trace_fd();
            return false;
        }
    }

    memcpy(g_trace_file_path, path_buf, (size_t)n + 1u);
    g_dropped_during_fd_swap = false;
    atomic_store_explicit(&g_trace_sink_error, false, memory_order_release);
    atomic_store_explicit(&g_trace_fd, fd, memory_order_release);
    atomic_store_explicit(&g_trace_header_fd, hfd, memory_order_release);
    atomic_store_explicit(&g_file_sink_configured, true, memory_order_release);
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

__attribute__((constructor)) static void rewind_trace_constructor(void) {
    pthread_once(&g_atfork_once, rewind_register_atfork);
    const char *shm_env = getenv(REWIND_TRACE_ENV_SHM);
    if (shm_env != NULL && shm_env[0] != '\0') {
        return;
    }
    const char *file_env = getenv(REWIND_TRACE_ENV_FILE);
    if (file_env == NULL || file_env[0] == '\0') {
        return;
    }
    int prev_in_hook = t_in_hook;
    t_in_hook = 1;
    (void)rewind_cache_and_update_trace_file_env(file_env);
    t_in_hook = prev_in_hook;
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
    if ((cur_head - base) > slot_count) {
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
        bool stale_wrap = ((cur_head - base) > slot_count);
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

static bool rewind_trace_sink_ready(void) {
    if (atomic_load_explicit(&g_init_state, memory_order_acquire) == 0) {
        rewind_ensure_init();
    }
    if (g_shm_ring != NULL) {
        return true;
    }
    if (atomic_load_explicit(&g_trace_sink_error, memory_order_acquire) ||
        !atomic_load_explicit(&g_file_sink_configured, memory_order_acquire)) {
        return false;
    }

    int saved_errno = errno;
    int old_cancel_state = PTHREAD_CANCEL_ENABLE;
    int cancel_rc =
        pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &old_cancel_state);
    rewind_lock_trace_fd();
    bool ready = false;
    if (!atomic_load_explicit(&g_trace_sink_error, memory_order_acquire) &&
        atomic_load_explicit(&g_file_sink_configured, memory_order_acquire)) {
        if (atomic_load_explicit(&g_trace_fd, memory_order_acquire) >= 0) {
            ready = true;
        } else {
            g_dropped_during_fd_swap = true;
        }
    }
    rewind_unlock_trace_fd();
    if (cancel_rc == 0) {
        int unused_state = 0;
        pthread_setcancelstate(old_cancel_state, &unused_state);
    }
    errno = saved_errno;
    return ready;
}

static void rewind_trace_emit_pair(uint8_t opcode,
                                   const char *requested,
                                   const char *resolved) {
    if (requested == NULL || requested[0] == '\0') {
        return;
    }

    char payload[REWIND_MAX_EVENT_SLOTS * REWIND_TRACE_SLOT_PATH_CAP];
    size_t req_len = strnlen(requested, REWIND_TRACE_MAX_PATH_LEN + 1u);
    bool truncated = (req_len > REWIND_TRACE_MAX_PATH_LEN);
    if (truncated) {
        req_len = REWIND_TRACE_MAX_PATH_LEN;
    }

    size_t len = req_len;
    bool has_resolved = (resolved != NULL && resolved[0] != '\0');
    if (has_resolved) {
        size_t res_len = strnlen(resolved, REWIND_TRACE_MAX_PATH_LEN + 1u);
        if (res_len > REWIND_TRACE_MAX_PATH_LEN) {
            res_len = REWIND_TRACE_MAX_PATH_LEN;
            truncated = true;
        }
        if (req_len + 1u + res_len <= sizeof(payload)) {
            memcpy(payload, requested, req_len);
            payload[req_len] = '\0';
            memcpy(payload + req_len + 1u, resolved, res_len);
            len = req_len + 1u + res_len;
        } else {
            memcpy(payload, requested, req_len);
            truncated = true;
        }
    } else {
        memcpy(payload, requested, req_len);
    }

    uint64_t dedup_hash = 0u;
    if (!truncated) {
        dedup_hash = rewind_fnv1a_path(opcode, payload, len);
        if (rewind_dedup_contains(dedup_hash)) {
            return;
        }
    }

    size_t n_slots = (len + REWIND_TRACE_SLOT_PATH_CAP - 1u) / REWIND_TRACE_SLOT_PATH_CAP;
    if (n_slots == 0u) {
        n_slots = 1u;
    }
    if (n_slots > REWIND_MAX_EVENT_SLOTS) {
        n_slots = REWIND_MAX_EVENT_SLOTS;
        len = REWIND_MAX_EVENT_SLOTS * REWIND_TRACE_SLOT_PATH_CAP;
        truncated = true;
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
            rewind_populate_slot(slot, slot_op, payload + offset, chunk_len, pid, base,
                                 fl, memory_order_release);
        }

        atomic_fetch_add_explicit(&hdr->written, (uint64_t)n_slots,
                                  memory_order_relaxed);
        if (!truncated) {
            rewind_dedup_insert(dedup_hash);
        }
    } else {
        bool write_ok = false;
        int old_cancel_state = PTHREAD_CANCEL_ENABLE;
        int cancel_rc =
            pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &old_cancel_state);
        rewind_lock_trace_fd();
        if (!atomic_load_explicit(&g_trace_sink_error, memory_order_acquire)) {
            int fd = atomic_load_explicit(&g_trace_fd, memory_order_seq_cst);
            if (fd >= 0) {
                t_trace_fd_writer_depth++;
                atomic_signal_fence(memory_order_seq_cst);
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
                        rewind_populate_slot(&batch[i], slot_op, payload + offset, chunk_len, pid,
                                             base, fl, memory_order_relaxed);
                    }

                    size_t total_bytes = n_slots * sizeof(RewindTraceSlot);
                    size_t written = 0u;
                    RewindWriteStatus wst =
                        rewind_write_all_fd(fd, batch, total_bytes, true, &written);
                    if (wst == REWIND_WRITE_OK) {
                        write_ok = true;
                    } else if (wst == REWIND_WRITE_ERROR ||
                               (written > 0u && written < total_bytes)) {
                        rewind_mark_file_sink_error_locked();
                    } else if (wst == REWIND_WRITE_FD_INVALIDATED &&
                               atomic_load_explicit(&g_file_sink_configured, memory_order_acquire)) {
                        g_dropped_during_fd_swap = true;
                    }
                } else if (atomic_load_explicit(&g_file_sink_configured, memory_order_acquire)) {
                    g_dropped_during_fd_swap = true;
                }
                atomic_fetch_sub_explicit(&g_trace_fd_writers, 1u, memory_order_release);
                atomic_signal_fence(memory_order_seq_cst);
                t_trace_fd_writer_depth--;
            } else if (atomic_load_explicit(&g_file_sink_configured, memory_order_acquire)) {
                g_dropped_during_fd_swap = true;
            }
        }
        rewind_unlock_trace_fd();
        if (cancel_rc == 0) {
            int unused_state = 0;
            pthread_setcancelstate(old_cancel_state, &unused_state);
        }
        if (write_ok && !truncated) {
            rewind_dedup_insert(dedup_hash);
        }
    }
}

__attribute__((unused)) static inline void rewind_trace_emit_resolved(
    uint8_t opcode, const char *path) {
    rewind_trace_emit_pair(opcode, path, NULL);
}

static bool rewind_join_dir_path_internal(const char *dir_buf,
                                          const char *path,
                                          char *buf,
                                          size_t buf_cap,
                                          bool allow_truncation) {
    if (buf == NULL || buf_cap == 0u) {
        return false;
    }
    char dir_copy[4096];
    size_t dlen = strnlen(dir_buf, sizeof(dir_copy));
    if (dlen == 0u || dlen >= sizeof(dir_copy) || dir_buf[0] != '/') {
        return false;
    }
    memcpy(dir_copy, dir_buf, dlen);
    dir_copy[dlen] = '\0';
    while (dlen > 1u && dir_copy[dlen - 1u] == '/') {
        dlen--;
        dir_copy[dlen] = '\0';
    }

    const char *rel = path;
    while (rel[0] == '.' && rel[1] == '/') {
        rel += 2;
        while (rel[0] == '/') {
            rel++;
        }
    }

    int n;
    if (rel[0] == '\0' || strcmp(rel, ".") == 0) {
        n = snprintf(buf, buf_cap, "%s", dir_copy);
    } else if (dlen == 1u && dir_copy[0] == '/') {
        n = snprintf(buf, buf_cap, "/%s", rel);
    } else {
        n = snprintf(buf, buf_cap, "%s/%s", dir_copy, rel);
    }
    if (n <= 0) {
        return false;
    }
    if (!allow_truncation && (size_t)n >= buf_cap) {
        return false;
    }
    return true;
}

static const char *rewind_join_dir_path(const char *dir_buf,
                                        const char *path,
                                        char *buf,
                                        size_t buf_cap) {
    return rewind_join_dir_path_internal(dir_buf, path, buf, buf_cap, true) ? buf : NULL;
}

static const char *rewind_resolve_cwd_path(const char *path,
                                           char *buf,
                                           size_t buf_cap) {
    if (path == NULL || path[0] == '\0') {
        return NULL;
    }
    if (path[0] == '/') {
        return path;
    }
    if (buf == NULL || buf_cap < 32u) {
        return NULL;
    }

    char cwd_buf[4096];
    int saved_errno = errno;
    if (getcwd(cwd_buf, sizeof(cwd_buf)) != NULL && cwd_buf[0] == '/') {
        const char *joined = rewind_join_dir_path(cwd_buf, path, buf, buf_cap);
        if (joined != NULL) {
            errno = saved_errno;
            return joined;
        }
    }
    errno = saved_errno;

    int n = snprintf(buf, buf_cap, "<unresolved-cwd>/%s", path);
    if (n > 0) {
        return buf;
    }
    return NULL;
}

static const char *rewind_resolve_at_path(int dirfd,
                                          const char *path,
                                          char *buf,
                                          size_t buf_cap) {
    if (path == NULL || path[0] == '\0') {
        return NULL;
    }
    if (path[0] == '/') {
        return path;
    }
#ifdef AT_FDCWD
    if (dirfd == AT_FDCWD) {
        return rewind_resolve_cwd_path(path, buf, buf_cap);
    }
#endif
    if (buf == NULL || buf_cap < 32u) {
        return NULL;
    }

    char dir_buf[4096];
    bool dir_ok = false;

#if defined(__APPLE__)
    if (dirfd >= 0 && fcntl(dirfd, F_GETPATH, dir_buf) != -1 && dir_buf[0] == '/') {
        dir_ok = true;
    }
#elif defined(__linux__)
    if (dirfd >= 0) {
        char proc_fd[64];
        int pn = snprintf(proc_fd, sizeof(proc_fd), "/proc/self/fd/%d", dirfd);
        if (pn > 0 && (size_t)pn < sizeof(proc_fd)) {
            ssize_t rlen = readlink(proc_fd, dir_buf, sizeof(dir_buf) - 1u);
            if (rlen > 0 && (size_t)rlen < sizeof(dir_buf) - 1u) {
                dir_buf[rlen] = '\0';
                if (dir_buf[0] == '/') {
                    dir_ok = true;
                }
            }
        }
    }
#endif

    if (dir_ok) {
        const char *joined = rewind_join_dir_path(dir_buf, path, buf, buf_cap);
        if (joined != NULL) {
            return joined;
        }
    }

    int n = snprintf(buf, buf_cap, "<unresolved-dirfd:%d>/%s", dirfd, path);
    if (n > 0) {
        return buf;
    }
    return NULL;
}

typedef enum {
    REWIND_RESOLVE_OK = 0,
    REWIND_RESOLVE_AMBIGUOUS_SYMLINK = 1,
    REWIND_RESOLVE_UNRESOLVED = 2
} RewindResolveStatus;

static bool rewind_split_parent_leaf(const char *effective,
                                     char *parent_buf,
                                     size_t parent_cap,
                                     char *leaf_buf,
                                     size_t leaf_cap) {
    if (effective == NULL || effective[0] != '/') {
        return false;
    }
    size_t elen = strlen(effective);
    while (elen > 1u && effective[elen - 1u] == '/') {
        elen--;
    }
    const char *slash = NULL;
    for (size_t i = elen; i > 0u; i--) {
        if (effective[i - 1u] == '/') {
            slash = effective + (i - 1u);
            break;
        }
    }
    if (slash == NULL) {
        return false;
    }
    size_t plen = (size_t)(slash - effective);
    size_t llen = elen - plen - 1u;
    if (llen == 0u || plen >= parent_cap || llen >= leaf_cap) {
        return false;
    }
    if (plen == 0u) {
        if (parent_cap < 2u) {
            return false;
        }
        parent_buf[0] = '/';
        parent_buf[1] = '\0';
    } else {
        memcpy(parent_buf, effective, plen);
        parent_buf[plen] = '\0';
    }
    memcpy(leaf_buf, slash + 1, llen);
    leaf_buf[llen] = '\0';
    return true;
}

static bool rewind_resolve_fd_path(int fd, char *buf, size_t buf_cap) {
    if (fd < 0 || buf == NULL || buf_cap < 2u) {
        return false;
    }
    int saved_errno = errno;
    bool ok = false;
#if defined(__APPLE__)
    char tmp[4096];
    if (fcntl(fd, F_GETPATH, tmp) != -1 && tmp[0] == '/') {
        size_t len = strnlen(tmp, buf_cap);
        if (len > 0u && len < buf_cap) {
            memcpy(buf, tmp, len + 1u);
            ok = true;
        }
    }
#elif defined(__linux__)
    char proc_fd[64];
    int pn = snprintf(proc_fd, sizeof(proc_fd), "/proc/self/fd/%d", fd);
    if (pn > 0 && (size_t)pn < sizeof(proc_fd)) {
        ssize_t rlen = readlink(proc_fd, buf, buf_cap - 1u);
        if (rlen > 0 && (size_t)rlen < buf_cap - 1u) {
            buf[rlen] = '\0';
            if (buf[0] == '/') {
                ok = true;
            }
        }
    }
#endif
    errno = saved_errno;
    return ok;
}

static RewindResolveStatus rewind_resolve_realpath_status(const char *effective,
                                                          bool follow_last,
                                                          char *buf,
                                                          size_t buf_cap) {
    if (effective == NULL || effective[0] != '/' || buf == NULL || buf_cap < 2u) {
        return REWIND_RESOLVE_UNRESOLVED;
    }
    int saved_errno = errno;
    RewindResolveStatus status = REWIND_RESOLVE_UNRESOLVED;
    char rp[PATH_MAX > 4096 ? PATH_MAX : 4096];
    size_t orig_len = strlen(effective);
    /* POSIX pathname resolution follows a symlink before a trailing '/', even for lstat(). */
    bool effective_follow_last =
        follow_last || (orig_len > 1u && effective[orig_len - 1u] == '/');

    if (effective_follow_last) {
        if (realpath(effective, rp) != NULL && rp[0] == '/') {
            size_t len = strnlen(rp, buf_cap);
            if (len > 0u && len < buf_cap) {
                memcpy(buf, rp, len + 1u);
                status = REWIND_RESOLVE_OK;
            }
        } else {
            char parent_buf[4096];
            char leaf_buf[4096];
            if (rewind_split_parent_leaf(effective, parent_buf, sizeof(parent_buf),
                                         leaf_buf, sizeof(leaf_buf)) &&
                strcmp(leaf_buf, ".") != 0 && strcmp(leaf_buf, "..") != 0 &&
                realpath(parent_buf, rp) != NULL && rp[0] == '/') {
                char cand_buf[4096];
                if (rewind_join_dir_path_internal(rp, leaf_buf, cand_buf, sizeof(cand_buf), false)) {
                    struct stat lst;
                    int lrc = lstat(cand_buf, &lst);
                    if (lrc == -1 && errno == ENOENT) {
                        size_t clen = strnlen(cand_buf, buf_cap);
                        if (clen > 0u && clen < buf_cap) {
                            memcpy(buf, cand_buf, clen + 1u);
                            status = REWIND_RESOLVE_OK;
                        }
                    } else if (lrc == 0 && S_ISLNK(lst.st_mode)) {
                        /* Dangling/unfollowable symlink on a following op must not collapse to rp/leaf. */
                        status = REWIND_RESOLVE_AMBIGUOUS_SYMLINK;
                    }
                }
            }
        }
    } else {
        char parent_buf[4096];
        char leaf_buf[4096];
        if (!rewind_split_parent_leaf(effective, parent_buf, sizeof(parent_buf),
                                      leaf_buf, sizeof(leaf_buf)) ||
            strcmp(leaf_buf, ".") == 0 || strcmp(leaf_buf, "..") == 0) {
            if (realpath(effective, rp) != NULL && rp[0] == '/') {
                size_t rlen = strnlen(rp, buf_cap);
                if (rlen > 0u && rlen < buf_cap) {
                    memcpy(buf, rp, rlen + 1u);
                    status = REWIND_RESOLVE_OK;
                }
            }
        } else if (realpath(parent_buf, rp) != NULL && rp[0] == '/') {
            if (rewind_join_dir_path_internal(rp, leaf_buf, buf, buf_cap, false)) {
                status = REWIND_RESOLVE_OK;
            }
        }
    }

    errno = saved_errno;
    return status;
}

static const char *rewind_resolve_for_emit(const char *effective,
                                           bool follow_last,
                                           char *target_buf,
                                           size_t target_cap) {
    if (effective == NULL || effective[0] != '/') {
        return NULL;
    }
    RewindResolveStatus st =
        rewind_resolve_realpath_status(effective, follow_last, target_buf, target_cap);
    if (st == REWIND_RESOLVE_OK) {
        return target_buf;
    }
    if (st == REWIND_RESOLVE_AMBIGUOUS_SYMLINK) {
        return "<unresolved-symlink>";
    }
    return "<unresolved-realpath>";
}

static void rewind_trace_emit_with_follow(uint8_t opcode, const char *path, bool follow_last) {
    if (path == NULL || path[0] == '\0') {
        return;
    }
    if (!rewind_trace_sink_ready()) {
        return;
    }
    char req_buf[4096];
    const char *effective = rewind_resolve_cwd_path(path, req_buf, sizeof(req_buf));
    if (effective == NULL) {
        return;
    }
    char target_buf[4096];
    const char *resolved =
        rewind_resolve_for_emit(effective, follow_last, target_buf, sizeof(target_buf));
    rewind_trace_emit_pair(opcode, effective, resolved);
}

static void rewind_trace_emit(uint8_t opcode, const char *path) {
    rewind_trace_emit_with_follow(opcode, path, true);
}

static void rewind_trace_emit_at_with_follow(uint8_t opcode,
                                             int dirfd,
                                             const char *path,
                                             bool follow_last) {
    if (path == NULL || path[0] == '\0') {
        return;
    }
    if (!rewind_trace_sink_ready()) {
        return;
    }
    char req_buf[4096];
    const char *effective = rewind_resolve_at_path(dirfd, path, req_buf, sizeof(req_buf));
    if (effective == NULL) {
        return;
    }
    char target_buf[4096];
    const char *resolved =
        rewind_resolve_for_emit(effective, follow_last, target_buf, sizeof(target_buf));
    rewind_trace_emit_pair(opcode, effective, resolved);
}

static void rewind_trace_emit_fd_resolved(uint8_t opcode,
                                          const char *effective_req,
                                          int fd,
                                          int oflag) {
    if (effective_req == NULL || effective_req[0] == '\0') {
        return;
    }
    if (!rewind_trace_sink_ready()) {
        return;
    }
    char target_buf[4096];
    const char *resolved = NULL;
    if (fd >= 0 && rewind_resolve_fd_path(fd, target_buf, sizeof(target_buf))) {
        resolved = target_buf;
    } else {
        bool follow_last = true;
#ifdef O_NOFOLLOW
        if ((oflag & O_NOFOLLOW) != 0) {
            follow_last = false;
        }
#endif
        if ((oflag & (O_CREAT | O_EXCL)) == (O_CREAT | O_EXCL)) {
            follow_last = false;
        }
        resolved = rewind_resolve_for_emit(effective_req, follow_last, target_buf, sizeof(target_buf));
    }
    rewind_trace_emit_pair(opcode, effective_req, resolved);
}

static inline uint8_t rewind_open_opcode(int oflag) {
    int acc = oflag & O_ACCMODE;
    if (acc == O_RDWR) {
        return (uint8_t)REWIND_TRACE_OP_OPEN_RDWR;
    }
    if (acc == O_WRONLY) {
        return (uint8_t)REWIND_TRACE_OP_OPEN_WRITE;
    }
    return (uint8_t)REWIND_TRACE_OP_OPEN;
}

static inline uint8_t rewind_fopen_opcode(const char *mode) {
    if (mode == NULL || mode[0] == '\0') {
        return (uint8_t)REWIND_TRACE_OP_FOPEN;
    }
    char base = mode[0];
    bool plus = false;
    for (const char *p = mode + 1; *p != '\0' && *p != ','; p++) {
        if (*p == '+') {
            plus = true;
            break;
        }
    }
    if (plus) {
        return (uint8_t)REWIND_TRACE_OP_OPEN_RDWR;
    }
    if (base == 'w' || base == 'a') {
        return (uint8_t)REWIND_TRACE_OP_OPEN_WRITE;
    }
    return (uint8_t)REWIND_TRACE_OP_FOPEN;
}

static inline int rewind_fopen_oflag(const char *mode) {
    if (mode == NULL || mode[0] != 'w') {
        return 0;
    }
    for (const char *p = mode + 1; *p != '\0' && *p != ','; p++) {
        if (*p == 'x') {
            return O_CREAT | O_EXCL;
        }
    }
    return 0;
}

#define REWIND_SPAWN_ACTIONS_CAP 64u

typedef struct {
    const posix_spawn_file_actions_t *key;
    bool in_use;
    bool has_cwd_change;
    bool cwd_unresolved;
    bool anchored_abs;
    int base_fd;
    uint64_t overridden_low_fds;
    bool has_overridden_high_fd;
    char dir_buf[4096];
} RewindSpawnActionsEntry;

static RewindSpawnActionsEntry g_spawn_actions[REWIND_SPAWN_ACTIONS_CAP];

static RewindSpawnActionsEntry *rewind_spawn_actions_find_locked(
    const posix_spawn_file_actions_t *fa) {
    if (fa == NULL) {
        return NULL;
    }
    for (size_t i = 0; i < REWIND_SPAWN_ACTIONS_CAP; i++) {
        if (g_spawn_actions[i].in_use && g_spawn_actions[i].key == fa) {
            return &g_spawn_actions[i];
        }
    }
    return NULL;
}

static void rewind_spawn_record_init(const posix_spawn_file_actions_t *fa) {
    if (fa == NULL) {
        return;
    }
    rewind_lock_spawn();
    RewindSpawnActionsEntry *slot = rewind_spawn_actions_find_locked(fa);
    if (slot == NULL) {
        for (size_t i = 0; i < REWIND_SPAWN_ACTIONS_CAP; i++) {
            if (!g_spawn_actions[i].in_use) {
                slot = &g_spawn_actions[i];
                break;
            }
        }
    }
    if (slot != NULL) {
        memset(slot, 0, sizeof(*slot));
        slot->key = fa;
        slot->in_use = true;
        slot->base_fd = -1;
    }
    rewind_unlock_spawn();
}

static void rewind_spawn_record_destroy(const posix_spawn_file_actions_t *fa) {
    if (fa == NULL) {
        return;
    }
    rewind_lock_spawn();
    RewindSpawnActionsEntry *slot = rewind_spawn_actions_find_locked(fa);
    if (slot != NULL) {
        memset(slot, 0, sizeof(*slot));
    }
    rewind_unlock_spawn();
}

static void rewind_spawn_record_fd_override(const posix_spawn_file_actions_t *fa, int fd) {
    if (fa == NULL) {
        return;
    }
    rewind_lock_spawn();
    RewindSpawnActionsEntry *slot = rewind_spawn_actions_find_locked(fa);
    if (slot != NULL) {
        if (fd >= 0 && fd < 64) {
            slot->overridden_low_fds |= (1ULL << fd);
        } else if (fd >= 64) {
            slot->has_overridden_high_fd = true;
        }
    }
    rewind_unlock_spawn();
}

static void rewind_spawn_record_chdir(const posix_spawn_file_actions_t *fa, const char *path) {
    if (fa == NULL) {
        return;
    }
    rewind_lock_spawn();
    RewindSpawnActionsEntry *slot = rewind_spawn_actions_find_locked(fa);
    if (slot != NULL) {
        slot->has_cwd_change = true;
        if (path == NULL || path[0] == '\0') {
            slot->cwd_unresolved = true;
        } else if (path[0] == '/') {
            size_t len = strnlen(path, sizeof(slot->dir_buf));
            if (len >= sizeof(slot->dir_buf)) {
                slot->cwd_unresolved = true;
            } else {
                memcpy(slot->dir_buf, path, len + 1u);
                slot->cwd_unresolved = false;
                slot->anchored_abs = true;
                slot->base_fd = -1;
            }
        } else if (!slot->cwd_unresolved) {
            if (slot->dir_buf[0] == '\0') {
                size_t len = strnlen(path, sizeof(slot->dir_buf));
                if (len >= sizeof(slot->dir_buf)) {
                    slot->cwd_unresolved = true;
                } else {
                    memcpy(slot->dir_buf, path, len + 1u);
                }
            } else {
                size_t cur_len = strlen(slot->dir_buf);
                size_t add_len = strnlen(path, sizeof(slot->dir_buf));
                bool need_slash = !(cur_len > 0u && slot->dir_buf[cur_len - 1u] == '/');
                size_t extra = (need_slash ? 1u : 0u) + add_len;
                if (add_len >= sizeof(slot->dir_buf) || cur_len + extra >= sizeof(slot->dir_buf)) {
                    slot->cwd_unresolved = true;
                } else {
                    if (need_slash) {
                        slot->dir_buf[cur_len++] = '/';
                    }
                    memcpy(slot->dir_buf + cur_len, path, add_len + 1u);
                }
            }
        }
    }
    rewind_unlock_spawn();
}

static void rewind_spawn_record_fchdir(const posix_spawn_file_actions_t *fa, int fd) {
    if (fa == NULL) {
        return;
    }
    rewind_lock_spawn();
    RewindSpawnActionsEntry *slot = rewind_spawn_actions_find_locked(fa);
    if (slot != NULL) {
        slot->has_cwd_change = true;
        bool overridden =
            (fd < 0) ||
            (fd < 64 ? ((slot->overridden_low_fds & (1ULL << fd)) != 0ULL)
                     : slot->has_overridden_high_fd);
        if (overridden) {
            slot->cwd_unresolved = true;
            slot->anchored_abs = false;
            slot->base_fd = -1;
            slot->dir_buf[0] = '\0';
        } else {
            slot->cwd_unresolved = false;
            slot->anchored_abs = false;
            slot->base_fd = fd;
            slot->dir_buf[0] = '\0';
        }
    }
    rewind_unlock_spawn();
}

static bool rewind_spawn_resolve_cwd_buf(const posix_spawn_file_actions_t *file_actions,
                                         char *cwd_out,
                                         size_t cwd_cap) {
    if (cwd_out == NULL || cwd_cap < 2u) {
        return false;
    }
    if (file_actions == NULL) {
        return getcwd(cwd_out, cwd_cap) != NULL && cwd_out[0] == '/';
    }

    RewindSpawnActionsEntry snap;
    bool found = false;
    rewind_lock_spawn();
    RewindSpawnActionsEntry *slot = rewind_spawn_actions_find_locked(file_actions);
    if (slot != NULL) {
        snap = *slot;
        found = true;
    }
    rewind_unlock_spawn();

    if (!found || snap.cwd_unresolved) {
        return false;
    }
    if (!snap.has_cwd_change) {
        return getcwd(cwd_out, cwd_cap) != NULL && cwd_out[0] == '/';
    }
    if (snap.anchored_abs) {
        size_t len = strnlen(snap.dir_buf, cwd_cap);
        if (len == 0u || len >= cwd_cap || snap.dir_buf[0] != '/') {
            return false;
        }
        memcpy(cwd_out, snap.dir_buf, len + 1u);
        return true;
    }

    char base_dir[4096];
    if (snap.base_fd >= 0) {
        if (!rewind_resolve_fd_path(snap.base_fd, base_dir, sizeof(base_dir))) {
            return false;
        }
    } else {
        if (getcwd(base_dir, sizeof(base_dir)) == NULL || base_dir[0] != '/') {
            return false;
        }
    }

    if (snap.dir_buf[0] == '\0') {
        size_t blen = strnlen(base_dir, cwd_cap);
        if (blen == 0u || blen >= cwd_cap) {
            return false;
        }
        memcpy(cwd_out, base_dir, blen + 1u);
        return true;
    }

    return rewind_join_dir_path_internal(base_dir, snap.dir_buf, cwd_out, cwd_cap, false);
}

static void rewind_trace_emit_posix_spawn(const posix_spawn_file_actions_t *file_actions,
                                          const char *path,
                                          bool search_path) {
    if (path == NULL || path[0] == '\0') {
        return;
    }
    if (!rewind_trace_sink_ready()) {
        return;
    }
    if (path[0] == '/') {
        rewind_trace_emit_with_follow(REWIND_TRACE_OP_EXEC, path, true);
        return;
    }

    if (!search_path || strchr(path, '/') != NULL) {
        char spawn_cwd[4096];
        char req_buf[4096];
        if (rewind_spawn_resolve_cwd_buf(file_actions, spawn_cwd, sizeof(spawn_cwd)) &&
            rewind_join_dir_path_internal(spawn_cwd, path, req_buf, sizeof(req_buf), false)) {
            char target_buf[4096];
            const char *resolved =
                rewind_resolve_for_emit(req_buf, true, target_buf, sizeof(target_buf));
            rewind_trace_emit_pair(REWIND_TRACE_OP_EXEC, req_buf, resolved);
            return;
        }
        int n = snprintf(req_buf, sizeof(req_buf), "<unresolved-spawn-cwd>/%s", path);
        if (n > 0) {
            rewind_trace_emit_pair(REWIND_TRACE_OP_EXEC, req_buf, NULL);
        }
        return;
    }

    /* On macOS, posix_spawnp(3) without '/' searches relative PATH entries in userspace
     * against the caller's cwd, then passes "<dir_seg>/<file>" to __posix_spawn where
     * file_actions (chdir/fchdir) run before exec; on Linux glibc, file_actions execute
     * before PATH lookup so relative PATH entries resolve directly in spawn_cwd. */
    char spawn_cwd[4096];
    bool have_spawn_cwd = rewind_spawn_resolve_cwd_buf(file_actions, spawn_cwd, sizeof(spawn_cwd));
#if defined(__APPLE__)
    char caller_cwd[4096];
    bool have_caller_cwd = (getcwd(caller_cwd, sizeof(caller_cwd)) != NULL && caller_cwd[0] == '/');
#endif
    const char *path_env = getenv("PATH");
    if (path_env == NULL) {
        path_env = "/bin:/usr/bin";
    }

    const char *cur = path_env;
    bool has_relative_entry = false;
    while (true) {
        const char *colon = strchr(cur, ':');
        size_t seg_len = colon != NULL ? (size_t)(colon - cur) : strlen(cur);
        char dir_seg[4096];
        char resolved_dir[4096];
        char cand[4096];

        if (seg_len < sizeof(dir_seg)) {
            if (seg_len == 0u) {
                dir_seg[0] = '.';
                dir_seg[1] = '\0';
            } else {
                memcpy(dir_seg, cur, seg_len);
                dir_seg[seg_len] = '\0';
            }

            if (dir_seg[0] == '/') {
                if (rewind_join_dir_path_internal(dir_seg, path, cand, sizeof(cand), false)) {
                    struct stat st;
                    if (rewind_raw_stat(cand, &st) == 0 && !S_ISDIR(st.st_mode) &&
                        access(cand, X_OK) == 0) {
                        char target_buf[4096];
                        const char *resolved =
                            rewind_resolve_for_emit(cand, true, target_buf, sizeof(target_buf));
                        rewind_trace_emit_pair(REWIND_TRACE_OP_EXEC, cand, resolved);
                        return;
                    }
                }
            } else {
                has_relative_entry = true;
#if defined(__APPLE__)
                if (have_caller_cwd &&
                    rewind_join_dir_path_internal(caller_cwd, dir_seg, resolved_dir,
                                                  sizeof(resolved_dir), false) &&
                    rewind_join_dir_path_internal(resolved_dir, path, cand, sizeof(cand), false)) {
                    struct stat st;
                    if (rewind_raw_stat(cand, &st) == 0 && !S_ISDIR(st.st_mode) &&
                        access(cand, X_OK) == 0) {
                        if (!have_spawn_cwd) {
                            char unresolved_buf[4096];
                            int n = (strcmp(dir_seg, ".") == 0)
                                ? snprintf(unresolved_buf, sizeof(unresolved_buf),
                                           "<unresolved-spawn-cwd>/%s", path)
                                : snprintf(unresolved_buf, sizeof(unresolved_buf),
                                           "<unresolved-spawn-cwd>/%s/%s", dir_seg, path);
                            if (n > 0) {
                                rewind_trace_emit_pair(REWIND_TRACE_OP_EXEC, unresolved_buf, NULL);
                            }
                            return;
                        }
                        char exec_dir[4096];
                        char exec_cand[4096];
                        if (rewind_join_dir_path_internal(spawn_cwd, dir_seg, exec_dir,
                                                          sizeof(exec_dir), false) &&
                            rewind_join_dir_path_internal(exec_dir, path, exec_cand,
                                                          sizeof(exec_cand), false)) {
                            char target_buf[4096];
                            const char *resolved = rewind_resolve_for_emit(
                                exec_cand, true, target_buf, sizeof(target_buf));
                            rewind_trace_emit_pair(REWIND_TRACE_OP_EXEC, exec_cand, resolved);
                            return;
                        }
                    }
                }
#else
                if (!have_spawn_cwd) {
                    int n = snprintf(cand, sizeof(cand), "<unresolved-spawn-cwd>/%s", path);
                    if (n > 0) {
                        rewind_trace_emit_pair(REWIND_TRACE_OP_EXEC, cand, NULL);
                    }
                    return;
                }
                if (rewind_join_dir_path_internal(spawn_cwd, dir_seg, resolved_dir,
                                                  sizeof(resolved_dir), false) &&
                    rewind_join_dir_path_internal(resolved_dir, path, cand, sizeof(cand), false)) {
                    struct stat st;
                    if (rewind_raw_stat(cand, &st) == 0 && !S_ISDIR(st.st_mode) &&
                        access(cand, X_OK) == 0) {
                        char target_buf[4096];
                        const char *resolved =
                            rewind_resolve_for_emit(cand, true, target_buf, sizeof(target_buf));
                        rewind_trace_emit_pair(REWIND_TRACE_OP_EXEC, cand, resolved);
                        return;
                    }
                }
#endif
            }
        }

        if (colon == NULL) {
            break;
        }
        cur = colon + 1;
    }

    char fallback_buf[4096];
    if (!have_spawn_cwd && (has_relative_entry || file_actions != NULL)) {
        if (snprintf(fallback_buf, sizeof(fallback_buf), "<unresolved-spawn-cwd>/%s", path) > 0) {
            rewind_trace_emit_pair(REWIND_TRACE_OP_EXEC, fallback_buf, NULL);
        }
    } else if (snprintf(fallback_buf, sizeof(fallback_buf), "<unresolved-path>/%s", path) > 0) {
        rewind_trace_emit_pair(REWIND_TRACE_OP_EXEC, fallback_buf, NULL);
    }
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

static void rewind_trace_guarded_follow(uint8_t opcode, const char *path, bool follow_last) {
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        rewind_trace_emit_with_follow(opcode, path, follow_last);
        t_in_hook = 0;
        errno = saved_errno;
    }
}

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
        rewind_trace_emit_with_follow(REWIND_TRACE_OP_RENAME, oldpath, false);
        rewind_trace_emit_with_follow(REWIND_TRACE_OP_RENAME, newpath, false);
        t_in_hook = 0;
        errno = saved_errno;
    }
}

static void rewind_trace_guarded_renameat(int olddirfd, const char *oldpath,
                                          int newdirfd, const char *newpath) {
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        rewind_trace_emit_at_with_follow(REWIND_TRACE_OP_RENAME, olddirfd, oldpath, false);
        rewind_trace_emit_at_with_follow(REWIND_TRACE_OP_RENAME, newdirfd, newpath, false);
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
    char req_buf[4096];
    const char *effective_req = NULL;
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        effective_req = rewind_resolve_cwd_path(path, req_buf, sizeof(req_buf));
        t_in_hook = 0;
        errno = saved_errno;
    }
    int fd = needs_mode ? open(path, oflag, mode) : open(path, oflag);
    if (effective_req != NULL && !t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        rewind_trace_emit_fd_resolved(rewind_open_opcode(oflag), effective_req, fd, oflag);
        t_in_hook = 0;
        errno = saved_errno;
    }
    return fd;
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
    char req_buf[4096];
    const char *effective_req = NULL;
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        effective_req = rewind_resolve_at_path(dirfd, path, req_buf, sizeof(req_buf));
        t_in_hook = 0;
        errno = saved_errno;
    }
    int fd = needs_mode ? openat(dirfd, path, oflag, mode) : openat(dirfd, path, oflag);
    if (effective_req != NULL && !t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        rewind_trace_emit_fd_resolved(rewind_open_opcode(oflag), effective_req, fd, oflag);
        t_in_hook = 0;
        errno = saved_errno;
    }
    return fd;
}

extern FILE *rewind_darwin_fopen(const char *path, const char *mode) __asm("_fopen");

static FILE *rewind_fopen(const char *path, const char *mode) {
    char req_buf[4096];
    const char *effective_req = NULL;
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        effective_req = rewind_resolve_cwd_path(path, req_buf, sizeof(req_buf));
        t_in_hook = 0;
        errno = saved_errno;
    }
    FILE *fp = fopen(path, mode);
    if (effective_req != NULL && !t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        int fd = (fp != NULL) ? fileno(fp) : -1;
        rewind_trace_emit_fd_resolved(
            rewind_fopen_opcode(mode), effective_req, fd, rewind_fopen_oflag(mode));
        t_in_hook = 0;
        errno = saved_errno;
    }
    return fp;
}

static FILE *rewind_fopen_plain(const char *path, const char *mode) {
    char req_buf[4096];
    const char *effective_req = NULL;
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        effective_req = rewind_resolve_cwd_path(path, req_buf, sizeof(req_buf));
        t_in_hook = 0;
        errno = saved_errno;
    }
    FILE *fp = rewind_darwin_fopen(path, mode);
    if (effective_req != NULL && !t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        int fd = (fp != NULL) ? fileno(fp) : -1;
        rewind_trace_emit_fd_resolved(
            rewind_fopen_opcode(mode), effective_req, fd, rewind_fopen_oflag(mode));
        t_in_hook = 0;
        errno = saved_errno;
    }
    return fp;
}

static int rewind_stat(const char *path, struct stat *buf) {
    rewind_trace_guarded(REWIND_TRACE_OP_STAT, path);
    return stat(path, buf);
}

static int rewind_lstat(const char *path, struct stat *buf) {
    rewind_trace_guarded_follow(REWIND_TRACE_OP_STAT, path, false);
    return lstat(path, buf);
}

static int rewind_execve(const char *path, char *const argv[], char *const envp[]) {
    rewind_trace_guarded(REWIND_TRACE_OP_EXEC, path);
    return execve(path, argv, envp);
}

static void rewind_trace_guarded_posix_spawn(const posix_spawn_file_actions_t *file_actions,
                                             const char *path,
                                             bool search_path) {
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        rewind_trace_emit_posix_spawn(file_actions, path, search_path);
        t_in_hook = 0;
        errno = saved_errno;
    }
}

static int rewind_posix_spawn_file_actions_init(posix_spawn_file_actions_t *file_actions) {
    int rc = posix_spawn_file_actions_init(file_actions);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_init(file_actions);
        errno = saved_errno;
    }
    return rc;
}

static int rewind_posix_spawn_file_actions_destroy(posix_spawn_file_actions_t *file_actions) {
    int rc = posix_spawn_file_actions_destroy(file_actions);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_destroy(file_actions);
        errno = saved_errno;
    }
    return rc;
}

static int rewind_posix_spawn_file_actions_addopen(posix_spawn_file_actions_t *file_actions,
                                                   int fd,
                                                   const char *path,
                                                   int oflag,
                                                   mode_t mode) {
    int rc = posix_spawn_file_actions_addopen(file_actions, fd, path, oflag, mode);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_fd_override(file_actions, fd);
        errno = saved_errno;
    }
    return rc;
}

static int rewind_posix_spawn_file_actions_adddup2(posix_spawn_file_actions_t *file_actions,
                                                   int fd,
                                                   int newfd) {
    int rc = posix_spawn_file_actions_adddup2(file_actions, fd, newfd);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_fd_override(file_actions, newfd);
        errno = saved_errno;
    }
    return rc;
}

static int rewind_posix_spawn_file_actions_addclose(posix_spawn_file_actions_t *file_actions,
                                                    int fd) {
    int rc = posix_spawn_file_actions_addclose(file_actions, fd);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_fd_override(file_actions, fd);
        errno = saved_errno;
    }
    return rc;
}

#if defined(__MAC_OS_X_VERSION_MIN_REQUIRED) && __MAC_OS_X_VERSION_MIN_REQUIRED >= 260000
static int rewind_posix_spawn_file_actions_addchdir(posix_spawn_file_actions_t *file_actions,
                                                    const char *path) {
    int rc = posix_spawn_file_actions_addchdir(file_actions, path);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_chdir(file_actions, path);
        errno = saved_errno;
    }
    return rc;
}

static int rewind_posix_spawn_file_actions_addfchdir(posix_spawn_file_actions_t *file_actions,
                                                     int fd) {
    int rc = posix_spawn_file_actions_addfchdir(file_actions, fd);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_fchdir(file_actions, fd);
        errno = saved_errno;
    }
    return rc;
}
#endif

#if defined(__clang__)
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
#endif

static int rewind_posix_spawn_file_actions_addchdir_np(posix_spawn_file_actions_t *file_actions,
                                                       const char *path) {
    int rc = posix_spawn_file_actions_addchdir_np(file_actions, path);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_chdir(file_actions, path);
        errno = saved_errno;
    }
    return rc;
}

static int rewind_posix_spawn_file_actions_addfchdir_np(posix_spawn_file_actions_t *file_actions,
                                                        int fd) {
    int rc = posix_spawn_file_actions_addfchdir_np(file_actions, fd);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_fchdir(file_actions, fd);
        errno = saved_errno;
    }
    return rc;
}

static int rewind_posix_spawn(pid_t *pid,
                              const char *path,
                              const posix_spawn_file_actions_t *file_actions,
                              const posix_spawnattr_t *attrp,
                              char *const argv[],
                              char *const envp[]) {
    rewind_trace_guarded_posix_spawn(file_actions, path, false);
    return posix_spawn(pid, path, file_actions, attrp, argv, envp);
}

static int rewind_posix_spawnp(pid_t *pid,
                               const char *file,
                               const posix_spawn_file_actions_t *file_actions,
                               const posix_spawnattr_t *attrp,
                               char *const argv[],
                               char *const envp[]) {
    rewind_trace_guarded_posix_spawn(file_actions, file, true);
    return posix_spawnp(pid, file, file_actions, attrp, argv, envp);
}

static int rewind_rename(const char *oldpath, const char *newpath) {
    rewind_trace_guarded_rename(oldpath, newpath);
    return rename(oldpath, newpath);
}

static int rewind_renameat(int olddirfd, const char *oldpath,
                           int newdirfd, const char *newpath) {
    rewind_trace_guarded_renameat(olddirfd, oldpath, newdirfd, newpath);
    return renameat(olddirfd, oldpath, newdirfd, newpath);
}

static int rewind_close(int fd) {
    return rewind_close_impl(fd, rewind_raw_close);
}

static int rewind_dup2(int oldfd, int newfd) {
    int rc = -1;
    rewind_lock_trace_fd();
    pthread_cleanup_push(rewind_cleanup_unlock_trace_fd, NULL);
    RewindFdGuard guard;
    rewind_init_fd_guard(&guard);
    if (oldfd != newfd) {
        rewind_prepare_single_fd_op_locked(newfd, &guard);
    }
    rc = dup2(oldfd, newfd);
    if (guard.invalidated_trace_fd >= 0 || guard.target_header_fd >= 0) {
        int saved_errno = errno;
        bool intact = rc < 0 && rewind_dup_error_leaves_fd_intact(saved_errno);
        rewind_finish_single_fd_op_locked(&guard, rc, intact);
        errno = saved_errno;
    }
    pthread_cleanup_pop(1);
    return rc;
}

DYLD_INTERPOSE(rewind_open, open)
DYLD_INTERPOSE(rewind_openat, openat)
DYLD_INTERPOSE(rewind_fopen, fopen)
DYLD_INTERPOSE(rewind_fopen_plain, rewind_darwin_fopen)
DYLD_INTERPOSE(rewind_stat, stat)
DYLD_INTERPOSE(rewind_lstat, lstat)
DYLD_INTERPOSE(rewind_execve, execve)
DYLD_INTERPOSE(rewind_posix_spawn, posix_spawn)
DYLD_INTERPOSE(rewind_posix_spawnp, posix_spawnp)
DYLD_INTERPOSE(rewind_posix_spawn_file_actions_init, posix_spawn_file_actions_init)
DYLD_INTERPOSE(rewind_posix_spawn_file_actions_destroy, posix_spawn_file_actions_destroy)
DYLD_INTERPOSE(rewind_posix_spawn_file_actions_addopen, posix_spawn_file_actions_addopen)
DYLD_INTERPOSE(rewind_posix_spawn_file_actions_adddup2, posix_spawn_file_actions_adddup2)
DYLD_INTERPOSE(rewind_posix_spawn_file_actions_addclose, posix_spawn_file_actions_addclose)
#if defined(__MAC_OS_X_VERSION_MIN_REQUIRED) && __MAC_OS_X_VERSION_MIN_REQUIRED >= 260000
DYLD_INTERPOSE(rewind_posix_spawn_file_actions_addchdir, posix_spawn_file_actions_addchdir)
DYLD_INTERPOSE(rewind_posix_spawn_file_actions_addfchdir, posix_spawn_file_actions_addfchdir)
#endif
DYLD_INTERPOSE(rewind_posix_spawn_file_actions_addchdir_np, posix_spawn_file_actions_addchdir_np)
DYLD_INTERPOSE(rewind_posix_spawn_file_actions_addfchdir_np, posix_spawn_file_actions_addfchdir_np)
#if defined(__clang__)
#pragma clang diagnostic pop
#endif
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
    char req_buf[4096];
    const char *effective_req = NULL;
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        real_fn = resolve_real_open();
        effective_req = rewind_resolve_cwd_path(path, req_buf, sizeof(req_buf));
        t_in_hook = 0;
        errno = saved_errno;
    } else {
        real_fn = resolve_real_open();
    }
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    int fd = needs_mode ? real_fn(path, oflag, mode) : real_fn(path, oflag, 0);
    if (effective_req != NULL && !t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        rewind_trace_emit_fd_resolved(rewind_open_opcode(oflag), effective_req, fd, oflag);
        t_in_hook = 0;
        errno = saved_errno;
    }
    return fd;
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
    char req_buf[4096];
    const char *effective_req = NULL;
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        real_fn = resolve_real_openat();
        effective_req = rewind_resolve_at_path(dirfd, path, req_buf, sizeof(req_buf));
        t_in_hook = 0;
        errno = saved_errno;
    } else {
        real_fn = resolve_real_openat();
    }
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    int fd = needs_mode ? real_fn(dirfd, path, oflag, mode) : real_fn(dirfd, path, oflag, 0);
    if (effective_req != NULL && !t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        rewind_trace_emit_fd_resolved(rewind_open_opcode(oflag), effective_req, fd, oflag);
        t_in_hook = 0;
        errno = saved_errno;
    }
    return fd;
}

__attribute__((visibility("default")))
FILE *fopen(const char *path, const char *mode) {
    rewind_real_fopen_t real_fn;
    char req_buf[4096];
    const char *effective_req = NULL;
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        real_fn = resolve_real_fopen();
        effective_req = rewind_resolve_cwd_path(path, req_buf, sizeof(req_buf));
        t_in_hook = 0;
        errno = saved_errno;
    } else {
        real_fn = resolve_real_fopen();
    }
    if (real_fn == NULL) {
        errno = ENOSYS;
        return NULL;
    }
    FILE *fp = real_fn(path, mode);
    if (effective_req != NULL && !t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        int fd = (fp != NULL) ? fileno(fp) : -1;
        rewind_trace_emit_fd_resolved(
            rewind_fopen_opcode(mode), effective_req, fd, rewind_fopen_oflag(mode));
        t_in_hook = 0;
        errno = saved_errno;
    }
    return fp;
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
                             rewind_trace_emit_with_follow(REWIND_TRACE_OP_STAT, path, false));
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    return real_fn(path, buf);
}

#if defined(__GLIBC__) && (!defined(_FILE_OFFSET_BITS) || _FILE_OFFSET_BITS != 64)
__attribute__((visibility("default")))
int open64(const char *path, int oflag, ...) {
    mode_t mode = 0;
    bool needs_mode = rewind_open_needs_mode(oflag);
    if (needs_mode) {
        va_list ap;
        va_start(ap, oflag);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }

    rewind_real_open64_t real_fn;
    char req_buf[4096];
    const char *effective_req = NULL;
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        real_fn = resolve_real_open64();
        effective_req = rewind_resolve_cwd_path(path, req_buf, sizeof(req_buf));
        t_in_hook = 0;
        errno = saved_errno;
    } else {
        real_fn = resolve_real_open64();
    }
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    int fd = needs_mode ? real_fn(path, oflag, mode) : real_fn(path, oflag, 0);
    if (effective_req != NULL && !t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        rewind_trace_emit_fd_resolved(rewind_open_opcode(oflag), effective_req, fd, oflag);
        t_in_hook = 0;
        errno = saved_errno;
    }
    return fd;
}

__attribute__((visibility("default")))
int openat64(int dirfd, const char *path, int oflag, ...) {
    mode_t mode = 0;
    bool needs_mode = rewind_open_needs_mode(oflag);
    if (needs_mode) {
        va_list ap;
        va_start(ap, oflag);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }

    rewind_real_openat64_t real_fn;
    char req_buf[4096];
    const char *effective_req = NULL;
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        real_fn = resolve_real_openat64();
        effective_req = rewind_resolve_at_path(dirfd, path, req_buf, sizeof(req_buf));
        t_in_hook = 0;
        errno = saved_errno;
    } else {
        real_fn = resolve_real_openat64();
    }
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    int fd = needs_mode ? real_fn(dirfd, path, oflag, mode) : real_fn(dirfd, path, oflag, 0);
    if (effective_req != NULL && !t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        rewind_trace_emit_fd_resolved(rewind_open_opcode(oflag), effective_req, fd, oflag);
        t_in_hook = 0;
        errno = saved_errno;
    }
    return fd;
}

__attribute__((visibility("default")))
FILE *fopen64(const char *path, const char *mode) {
    rewind_real_fopen64_t real_fn;
    char req_buf[4096];
    const char *effective_req = NULL;
    if (!t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        real_fn = resolve_real_fopen64();
        effective_req = rewind_resolve_cwd_path(path, req_buf, sizeof(req_buf));
        t_in_hook = 0;
        errno = saved_errno;
    } else {
        real_fn = resolve_real_fopen64();
    }
    if (real_fn == NULL) {
        errno = ENOSYS;
        return NULL;
    }
    FILE *fp = real_fn(path, mode);
    if (effective_req != NULL && !t_in_hook) {
        int saved_errno = errno;
        t_in_hook = 1;
        int fd = (fp != NULL) ? fileno(fp) : -1;
        rewind_trace_emit_fd_resolved(
            rewind_fopen_opcode(mode), effective_req, fd, rewind_fopen_oflag(mode));
        t_in_hook = 0;
        errno = saved_errno;
    }
    return fp;
}

__attribute__((visibility("default")))
int stat64(const char *path, struct stat64 *buf) {
    rewind_real_stat64_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_stat64,
                             rewind_trace_emit_with_follow(REWIND_TRACE_OP_STAT, path, true));
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    return real_fn(path, buf);
}

__attribute__((visibility("default")))
int lstat64(const char *path, struct stat64 *buf) {
    rewind_real_lstat64_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_lstat64,
                             rewind_trace_emit_with_follow(REWIND_TRACE_OP_STAT, path, false));
    if (real_fn == NULL) {
        errno = ENOSYS;
        return -1;
    }
    return real_fn(path, buf);
}
#endif

__attribute__((visibility("default")))
int execve(const char *path, char *const argv[], char *const envp[]) {
    rewind_real_execve_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_execve,
                             rewind_trace_emit_with_follow(REWIND_TRACE_OP_EXEC, path, true));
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
                             rewind_trace_emit_posix_spawn(file_actions, path, false));
    if (real_fn == NULL) {
        return ENOSYS;
    }
    return real_fn(pid, path, file_actions, attrp, argv, envp);
}

__attribute__((visibility("default")))
int posix_spawnp(pid_t *pid,
                 const char *file,
                 const posix_spawn_file_actions_t *file_actions,
                 const posix_spawnattr_t *attrp,
                 char *const argv[],
                 char *const envp[]) {
    rewind_real_posix_spawnp_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_posix_spawnp,
                             rewind_trace_emit_posix_spawn(file_actions, file, true));
    if (real_fn == NULL) {
        return ENOSYS;
    }
    return real_fn(pid, file, file_actions, attrp, argv, envp);
}

__attribute__((visibility("default")))
int posix_spawn_file_actions_init(posix_spawn_file_actions_t *file_actions) {
    rewind_real_spawn_fa_init_t real_fn = resolve_real_posix_spawn_file_actions_init();
    if (real_fn == NULL) {
        return ENOSYS;
    }
    int rc = real_fn(file_actions);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_init(file_actions);
        errno = saved_errno;
    }
    return rc;
}

__attribute__((visibility("default")))
int posix_spawn_file_actions_destroy(posix_spawn_file_actions_t *file_actions) {
    rewind_real_spawn_fa_destroy_t real_fn = resolve_real_posix_spawn_file_actions_destroy();
    if (real_fn == NULL) {
        return ENOSYS;
    }
    int rc = real_fn(file_actions);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_destroy(file_actions);
        errno = saved_errno;
    }
    return rc;
}

__attribute__((visibility("default")))
int posix_spawn_file_actions_addopen(posix_spawn_file_actions_t *file_actions,
                                     int fd,
                                     const char *path,
                                     int oflag,
                                     mode_t mode) {
    rewind_real_spawn_fa_addopen_t real_fn = resolve_real_posix_spawn_file_actions_addopen();
    if (real_fn == NULL) {
        return ENOSYS;
    }
    int rc = real_fn(file_actions, fd, path, oflag, mode);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_fd_override(file_actions, fd);
        errno = saved_errno;
    }
    return rc;
}

__attribute__((visibility("default")))
int posix_spawn_file_actions_adddup2(posix_spawn_file_actions_t *file_actions,
                                     int fd,
                                     int newfd) {
    rewind_real_spawn_fa_adddup2_t real_fn = resolve_real_posix_spawn_file_actions_adddup2();
    if (real_fn == NULL) {
        return ENOSYS;
    }
    int rc = real_fn(file_actions, fd, newfd);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_fd_override(file_actions, newfd);
        errno = saved_errno;
    }
    return rc;
}

__attribute__((visibility("default")))
int posix_spawn_file_actions_addclose(posix_spawn_file_actions_t *file_actions, int fd) {
    rewind_real_spawn_fa_addclose_t real_fn = resolve_real_posix_spawn_file_actions_addclose();
    if (real_fn == NULL) {
        return ENOSYS;
    }
    int rc = real_fn(file_actions, fd);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_fd_override(file_actions, fd);
        errno = saved_errno;
    }
    return rc;
}

#if defined(__GLIBC__) && (__GLIBC__ > 2 || (__GLIBC__ == 2 && __GLIBC_MINOR__ >= 29))
__attribute__((visibility("default")))
int posix_spawn_file_actions_addchdir_np(posix_spawn_file_actions_t *file_actions,
                                         const char *path) {
    rewind_real_spawn_fa_addchdir_np_t real_fn =
        resolve_real_posix_spawn_file_actions_addchdir_np();
    if (real_fn == NULL) {
        return ENOSYS;
    }
    int rc = real_fn(file_actions, path);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_chdir(file_actions, path);
        errno = saved_errno;
    }
    return rc;
}

__attribute__((visibility("default")))
int posix_spawn_file_actions_addfchdir_np(posix_spawn_file_actions_t *file_actions, int fd) {
    rewind_real_spawn_fa_addfchdir_np_t real_fn =
        resolve_real_posix_spawn_file_actions_addfchdir_np();
    if (real_fn == NULL) {
        return ENOSYS;
    }
    int rc = real_fn(file_actions, fd);
    if (rc == 0) {
        int saved_errno = errno;
        rewind_spawn_record_fchdir(file_actions, fd);
        errno = saved_errno;
    }
    return rc;
}
#endif

__attribute__((visibility("default")))
int rename(const char *oldpath, const char *newpath) {
    rewind_real_rename_t real_fn;
    REWIND_RESOLVE_AND_TRACE(real_fn, resolve_real_rename, {
        rewind_trace_emit_with_follow(REWIND_TRACE_OP_RENAME, oldpath, false);
        rewind_trace_emit_with_follow(REWIND_TRACE_OP_RENAME, newpath, false);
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
        rewind_trace_emit_at_with_follow(REWIND_TRACE_OP_RENAME, olddirfd, oldpath, false);
        rewind_trace_emit_at_with_follow(REWIND_TRACE_OP_RENAME, newdirfd, newpath, false);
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
    return rewind_close_impl(fd, real_fn);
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
    RewindFdGuard guard;
    rewind_init_fd_guard(&guard);
    if (oldfd != newfd) {
        rewind_prepare_single_fd_op_locked(newfd, &guard);
    }
    rc = real_fn(oldfd, newfd);
    if (guard.invalidated_trace_fd >= 0 || guard.target_header_fd >= 0) {
        int saved_errno = errno;
        bool intact = rc < 0 && rewind_dup_error_leaves_fd_intact(saved_errno);
        rewind_finish_single_fd_op_locked(&guard, rc, intact);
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
    RewindFdGuard guard;
    rewind_init_fd_guard(&guard);
    if (oldfd != newfd) {
        rewind_prepare_single_fd_op_locked(newfd, &guard);
    }
    rc = real_fn(oldfd, newfd, flags);
    if (guard.invalidated_trace_fd >= 0 || guard.target_header_fd >= 0) {
        int saved_errno = errno;
        bool intact = rc < 0 && rewind_dup_error_leaves_fd_intact(saved_errno);
        rewind_finish_single_fd_op_locked(&guard, rc, intact);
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
    RewindRangeFdGuard guard;
    rewind_prepare_range_fd_op_locked(first, last, flags, &guard);
    rc = real_fn(first, last, flags);
    if (guard.invalidated_trace_fd >= 0 || guard.header_in_range) {
        int saved_errno = errno;
        bool intact = rc < 0 && rewind_close_range_error_leaves_fd_intact(saved_errno);
        rewind_finish_range_fd_op_locked(&guard, rc, intact);
        errno = saved_errno;
    }
    pthread_cleanup_pop(1);
    return rc;
}
#endif

#endif
