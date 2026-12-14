#define PY_SSIZE_T_CLEAN
#include <Python.h>

#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#ifndef __STDC_NO_ATOMICS__
#include <stdatomic.h>
#endif

#define REWIND_ACTION_DISABLE 0
#define REWIND_ACTION_MEM_TRACE 1
#define REWIND_ACTION_SHARED_PREEMPT 2
#define REWIND_ACTION_RMW_COMMIT 3

#define REWIND_RING_CAPACITY 65536u
#define REWIND_RING_MASK (REWIND_RING_CAPACITY - 1u)

#define REWIND_SLOT_EMPTY ((uintptr_t)0)
#define REWIND_SLOT_TOMBSTONE ((uintptr_t)1)
#define REWIND_TABLE_INIT_CAP 1024u

typedef struct {
    uint64_t obj_id;
    uint64_t key_hash;
    uint32_t tid;
    uint32_t step;
    uint32_t code_id_low;
    uint16_t offset;
    uint8_t kind;
    uint8_t flags;
} RewindMemEvent;

_Static_assert(sizeof(RewindMemEvent) == 32, "RewindMemEvent must be 32 bytes");

typedef struct {
    uint32_t tid;
    uint32_t in_callback;
    uint64_t step;
    uint64_t last_code_ptr;
    uint32_t last_offset;
} RewindTls;

typedef struct {
    uintptr_t key;
    uint8_t *bitmap;
    size_t bitmap_len;
    size_t code_words;
#if PY_VERSION_HEX < 0x030C0000
    PyObject *weakref;
#endif
} BitmapSlot;

typedef struct {
    uint64_t seq;
    RewindMemEvent ev;
} RewindDrainItem;

static RewindMemEvent g_ring[REWIND_RING_CAPACITY];

static inline void cpu_pause(void) {
#if defined(__x86_64__) || defined(_M_X64) || defined(__i386__)
    __asm__ __volatile__("pause");
#elif defined(__aarch64__) || defined(__arm__)
    __asm__ __volatile__("yield");
#endif
}

#ifndef __STDC_NO_ATOMICS__
static _Atomic uint64_t g_ring_slot_seq[REWIND_RING_CAPACITY];
static _Atomic uint8_t g_ring_slot_lock[REWIND_RING_CAPACITY];
static _Atomic uint64_t g_ring_write_seq = 0;
static _Atomic uint64_t g_ring_read_seq = 0;
static _Atomic uint64_t g_ring_gen = 0;
static _Atomic uint64_t g_ring_session_id = 1;
static atomic_flag g_tables_registry_lock = ATOMIC_FLAG_INIT;
static atomic_flag g_watcher_lock = ATOMIC_FLAG_INIT;
static atomic_flag g_ring_cursor_lock = ATOMIC_FLAG_INIT;
static atomic_flag g_ring_clear_lock = ATOMIC_FLAG_INIT;
static atomic_flag g_ring_drain_lock = ATOMIC_FLAG_INIT;

static inline void registry_lock(void) {
    while (atomic_flag_test_and_set_explicit(&g_tables_registry_lock, memory_order_acquire)) {
        cpu_pause();
    }
}

static inline void registry_unlock(void) {
    atomic_flag_clear_explicit(&g_tables_registry_lock, memory_order_release);
}

static inline void watcher_lock(void) {
    while (atomic_flag_test_and_set_explicit(&g_watcher_lock, memory_order_acquire)) {
        cpu_pause();
    }
}

static inline void watcher_unlock(void) {
    atomic_flag_clear_explicit(&g_watcher_lock, memory_order_release);
}

static inline void cursor_lock(void) {
    while (atomic_flag_test_and_set_explicit(&g_ring_cursor_lock, memory_order_acquire)) {
        cpu_pause();
    }
}

static inline void cursor_unlock(void) {
    atomic_flag_clear_explicit(&g_ring_cursor_lock, memory_order_release);
}

static inline void clear_lock(void) {
    while (atomic_flag_test_and_set_explicit(&g_ring_clear_lock, memory_order_acquire)) {
        cpu_pause();
    }
}

static inline void clear_unlock(void) {
    atomic_flag_clear_explicit(&g_ring_clear_lock, memory_order_release);
}

static inline void drain_lock(void) {
    while (atomic_flag_test_and_set_explicit(&g_ring_drain_lock, memory_order_acquire)) {
        cpu_pause();
    }
}

static inline void drain_unlock(void) {
    atomic_flag_clear_explicit(&g_ring_drain_lock, memory_order_release);
}

static inline void slot_lock(size_t idx) {
    for (;;) {
        if (atomic_load_explicit(&g_ring_slot_lock[idx], memory_order_relaxed) == 0u &&
            atomic_exchange_explicit(&g_ring_slot_lock[idx], 1u, memory_order_acquire) == 0u) {
            return;
        }
        cpu_pause();
    }
}

static inline void slot_unlock(size_t idx) {
    atomic_store_explicit(&g_ring_slot_lock[idx], 0u, memory_order_release);
}
#else
static volatile uint64_t g_ring_slot_seq[REWIND_RING_CAPACITY];
static volatile uint8_t g_ring_slot_lock[REWIND_RING_CAPACITY];
static volatile uint64_t g_ring_write_seq = 0;
static volatile uint64_t g_ring_read_seq = 0;
static volatile uint64_t g_ring_gen = 0;
static volatile uint64_t g_ring_session_id = 1;
static volatile int g_tables_registry_lock_flag = 0;
static volatile int g_watcher_lock_flag = 0;
static volatile int g_ring_cursor_lock_flag = 0;
static volatile int g_ring_clear_lock_flag = 0;
static volatile int g_ring_drain_lock_flag = 0;

static inline void registry_lock(void) {
    while (g_tables_registry_lock_flag) {
        cpu_pause();
    }
    g_tables_registry_lock_flag = 1;
}

static inline void registry_unlock(void) {
    g_tables_registry_lock_flag = 0;
}

static inline void watcher_lock(void) {
    while (g_watcher_lock_flag) {
        cpu_pause();
    }
    g_watcher_lock_flag = 1;
}

static inline void watcher_unlock(void) {
    g_watcher_lock_flag = 0;
}

static inline void cursor_lock(void) {
    while (g_ring_cursor_lock_flag) {
        cpu_pause();
    }
    g_ring_cursor_lock_flag = 1;
}

static inline void cursor_unlock(void) {
    g_ring_cursor_lock_flag = 0;
}

static inline void clear_lock(void) {
    while (g_ring_clear_lock_flag) {
        cpu_pause();
    }
    g_ring_clear_lock_flag = 1;
}

static inline void clear_unlock(void) {
    g_ring_clear_lock_flag = 0;
}

static inline void drain_lock(void) {
    while (g_ring_drain_lock_flag) {
        cpu_pause();
    }
    g_ring_drain_lock_flag = 1;
}

static inline void drain_unlock(void) {
    g_ring_drain_lock_flag = 0;
}

static inline void slot_lock(size_t idx) {
    while (g_ring_slot_lock[idx]) {
        cpu_pause();
    }
    g_ring_slot_lock[idx] = 1u;
}

static inline void slot_unlock(size_t idx) {
    g_ring_slot_lock[idx] = 0u;
}

#define memory_order_relaxed 0
#define memory_order_acquire 0
#define memory_order_release 0
#define memory_order_acq_rel 0

static inline uint64_t atomic_load_explicit(const volatile uint64_t *p, int order) {
    (void)order;
    return *p;
}

static inline void atomic_store_explicit(volatile uint64_t *p, uint64_t v, int order) {
    (void)order;
    *p = v;
}
#endif

static _Thread_local RewindTls g_tls = {0, 0, 0, 0, 0};

typedef struct BitmapTableCore {
    BitmapSlot *slots;
    size_t cap;
    size_t count;
    size_t used;
#ifndef __STDC_NO_ATOMICS__
    atomic_flag lock;
#else
    volatile int lock_flag;
#endif
    struct BitmapTableCore *reg_prev;
    struct BitmapTableCore *reg_next;
    int registered;
} BitmapTableCore;

static inline void tbl_lock(BitmapTableCore *tbl) {
#ifndef __STDC_NO_ATOMICS__
    while (atomic_flag_test_and_set_explicit(&tbl->lock, memory_order_acquire)) {
        cpu_pause();
    }
#else
    while (tbl->lock_flag) {
        cpu_pause();
    }
    tbl->lock_flag = 1;
#endif
}

static inline void tbl_unlock(BitmapTableCore *tbl) {
#ifndef __STDC_NO_ATOMICS__
    atomic_flag_clear_explicit(&tbl->lock, memory_order_release);
#else
    tbl->lock_flag = 0;
#endif
}

static BitmapTableCore *g_all_tables_head = NULL;
#ifndef __STDC_NO_ATOMICS__
static BitmapTableCore g_default_table = {
    NULL, 0u, 0u, 0u, ATOMIC_FLAG_INIT, NULL, NULL, 0
};
#else
static BitmapTableCore g_default_table = {
    NULL, 0u, 0u, 0u, 0, NULL, NULL, 0
};
#endif
static int g_active_module_count = 0;
static size_t g_active_table_count = 0u;

#if PY_VERSION_HEX >= 0x030C0000
static int g_code_watcher_id = -1;
static int rewind_code_watcher(PyCodeEvent event, PyCodeObject *co);

static int ensure_code_watcher_locked(void) {
    if (g_code_watcher_id < 0) {
        g_code_watcher_id = PyCode_AddWatcher(rewind_code_watcher);
        if (g_code_watcher_id < 0) {
            return -1;
        }
    }
    return 0;
}
#endif

static void table_registry_add_locked(BitmapTableCore *tbl) {
    if (!tbl->registered) {
        tbl->reg_prev = NULL;
        tbl->reg_next = g_all_tables_head;
        if (g_all_tables_head != NULL) {
            g_all_tables_head->reg_prev = tbl;
        }
        g_all_tables_head = tbl;
        tbl->registered = 1;
    }
}

static void table_registry_remove_locked(BitmapTableCore *tbl) {
    if (tbl->registered) {
        if (tbl->reg_prev != NULL) {
            tbl->reg_prev->reg_next = tbl->reg_next;
        } else if (g_all_tables_head == tbl) {
            g_all_tables_head = tbl->reg_next;
        }
        if (tbl->reg_next != NULL) {
            tbl->reg_next->reg_prev = tbl->reg_prev;
        }
        tbl->reg_prev = NULL;
        tbl->reg_next = NULL;
        tbl->registered = 0;
    }
}

static inline size_t hash_ptr(uintptr_t ptr, size_t mask) {
    uint64_t x = (uint64_t)ptr;
    x ^= x >> 33;
    x *= 0xff51afd7ed558ccdULL;
    x ^= x >> 33;
    x *= 0xc4ceb9fe1a85ec53ULL;
    x ^= x >> 33;
    return (size_t)x & mask;
}

static int table_rehash_locked(
    BitmapTableCore *tbl,
    size_t new_cap,
    PyObject ***out_dead_wrs,
    size_t *out_dead_count
) {
    BitmapSlot *new_table = (BitmapSlot *)calloc(new_cap, sizeof(BitmapSlot));
    if (new_table == NULL) {
        return -1;
    }
#if PY_VERSION_HEX < 0x030C0000
    PyObject **dead_wrs = NULL;
    size_t dead_count = 0u;
    if (tbl->count > 0u) {
        dead_wrs = (PyObject **)malloc(tbl->count * sizeof(PyObject *));
    }
#else
    (void)out_dead_wrs;
    (void)out_dead_count;
#endif
    size_t mask = new_cap - 1u;
    size_t live = 0;
    for (size_t i = 0; i < tbl->cap; ++i) {
        uintptr_t k = tbl->slots[i].key;
        if (k != REWIND_SLOT_EMPTY && k != REWIND_SLOT_TOMBSTONE) {
#if PY_VERSION_HEX < 0x030C0000
            if (tbl->slots[i].weakref == NULL ||
                PyWeakref_GET_OBJECT(tbl->slots[i].weakref) != (PyObject *)k) {
                if (dead_wrs != NULL) {
                    free(tbl->slots[i].bitmap);
                    dead_wrs[dead_count++] = tbl->slots[i].weakref;
                    continue;
                }
                /* If OOM prevented collecting dead_wrs, clear bitmap safely and keep slot until evicted outside lock */
                free(tbl->slots[i].bitmap);
                tbl->slots[i].bitmap = NULL;
                tbl->slots[i].bitmap_len = 0u;
                tbl->slots[i].code_words = 0u;
            }
#endif
            size_t idx = hash_ptr(k, mask);
            while (new_table[idx].key != REWIND_SLOT_EMPTY) {
                idx = (idx + 1u) & mask;
            }
            new_table[idx] = tbl->slots[i];
            live += 1u;
        }
    }
    free(tbl->slots);
    tbl->slots = new_table;
    tbl->cap = new_cap;
    tbl->count = live;
    tbl->used = live;
#if PY_VERSION_HEX < 0x030C0000
    *out_dead_wrs = dead_wrs;
    *out_dead_count = dead_count;
#endif
    return 0;
}

static int table_set(
    BitmapTableCore *tbl,
    uintptr_t key,
    PyObject *code_obj,
    const uint8_t *src,
    size_t bitmap_len,
    size_t code_words
) {
    uint8_t *copy = NULL;
    if (bitmap_len > 0u) {
        copy = (uint8_t *)malloc(bitmap_len);
        if (copy == NULL) {
            return -1;
        }
        memcpy(copy, src, bitmap_len);
    }
#if PY_VERSION_HEX < 0x030C0000
    PyObject *wr = PyWeakref_NewRef(code_obj, NULL);
    if (wr == NULL) {
        free(copy);
        return -2;
    }
#else
    (void)code_obj;
#endif

    PyObject **dead_wrs = NULL;
    size_t dead_count = 0u;
    uint8_t *old_bm = NULL;
    PyObject *old_wr = NULL;

    tbl_lock(tbl);
    if (tbl->cap == 0u) {
        if (table_rehash_locked(tbl, REWIND_TABLE_INIT_CAP, &dead_wrs, &dead_count) < 0) {
            tbl_unlock(tbl);
            free(copy);
#if PY_VERSION_HEX < 0x030C0000
            Py_DECREF(wr);
#endif
            return -1;
        }
    } else if ((tbl->used + 1u) * 10u >= tbl->cap * 7u) {
        size_t next_cap = (tbl->count * 2u >= tbl->cap) ? (tbl->cap * 2u) : tbl->cap;
        if (next_cap < REWIND_TABLE_INIT_CAP) {
            next_cap = REWIND_TABLE_INIT_CAP;
        }
        if (table_rehash_locked(tbl, next_cap, &dead_wrs, &dead_count) < 0) {
            tbl_unlock(tbl);
            free(copy);
#if PY_VERSION_HEX < 0x030C0000
            Py_DECREF(wr);
#endif
            return -1;
        }
    }

    size_t mask = tbl->cap - 1u;
    size_t idx = hash_ptr(key, mask);
    size_t first_tombstone = (size_t)-1;

    for (;;) {
        uintptr_t cur = tbl->slots[idx].key;
        if (cur == key) {
            old_bm = tbl->slots[idx].bitmap;
            tbl->slots[idx].bitmap = copy;
            tbl->slots[idx].bitmap_len = bitmap_len;
            tbl->slots[idx].code_words = code_words;
#if PY_VERSION_HEX < 0x030C0000
            old_wr = tbl->slots[idx].weakref;
            tbl->slots[idx].weakref = wr;
#endif
            break;
        }
        if (cur == REWIND_SLOT_EMPTY) {
            size_t target = (first_tombstone != (size_t)-1) ? first_tombstone : idx;
            if (tbl->slots[target].key == REWIND_SLOT_EMPTY) {
                tbl->used += 1u;
            }
            tbl->slots[target].key = key;
            tbl->slots[target].bitmap = copy;
            tbl->slots[target].bitmap_len = bitmap_len;
            tbl->slots[target].code_words = code_words;
#if PY_VERSION_HEX < 0x030C0000
            tbl->slots[target].weakref = wr;
#endif
            tbl->count += 1u;
            break;
        }
        if (cur == REWIND_SLOT_TOMBSTONE && first_tombstone == (size_t)-1) {
            first_tombstone = idx;
        }
        idx = (idx + 1u) & mask;
    }
    tbl_unlock(tbl);

    free(old_bm);
#if PY_VERSION_HEX < 0x030C0000
    if (old_wr != NULL && Py_IsInitialized()) {
        Py_DECREF(old_wr);
    }
    if (dead_wrs != NULL) {
        if (Py_IsInitialized()) {
            for (size_t i = 0; i < dead_count; ++i) {
                Py_XDECREF(dead_wrs[i]);
            }
        }
        free(dead_wrs);
    }
#else
    (void)old_wr;
    (void)dead_wrs;
    (void)dead_count;
#endif
    return 0;
}

static void table_delete(BitmapTableCore *tbl, uintptr_t key) {
    if (key == REWIND_SLOT_EMPTY || key == REWIND_SLOT_TOMBSTONE) {
        return;
    }
    uint8_t *old_bm = NULL;
    PyObject *old_wr = NULL;
    tbl_lock(tbl);
    if (tbl->cap == 0u || tbl->count == 0u) {
        tbl_unlock(tbl);
        return;
    }
    size_t mask = tbl->cap - 1u;
    size_t idx = hash_ptr(key, mask);
    for (;;) {
        uintptr_t cur = tbl->slots[idx].key;
        if (cur == key) {
            old_bm = tbl->slots[idx].bitmap;
            tbl->slots[idx].bitmap = NULL;
            tbl->slots[idx].bitmap_len = 0u;
            tbl->slots[idx].code_words = 0u;
#if PY_VERSION_HEX < 0x030C0000
            old_wr = tbl->slots[idx].weakref;
            tbl->slots[idx].weakref = NULL;
#endif
            tbl->slots[idx].key = REWIND_SLOT_TOMBSTONE;
            tbl->count -= 1u;
            break;
        }
        if (cur == REWIND_SLOT_EMPTY) {
            break;
        }
        idx = (idx + 1u) & mask;
    }
    tbl_unlock(tbl);
    free(old_bm);
#if PY_VERSION_HEX < 0x030C0000
    if (old_wr != NULL && Py_IsInitialized()) {
        Py_DECREF(old_wr);
    }
#else
    (void)old_wr;
#endif
}

static void table_clear_all(BitmapTableCore *tbl, int free_backing) {
    (void)free_backing;
    tbl_lock(tbl);
    BitmapSlot *old_slots = tbl->slots;
    size_t old_cap = tbl->cap;
    tbl->slots = NULL;
    tbl->cap = 0u;
    tbl->count = 0u;
    tbl->used = 0u;
    tbl_unlock(tbl);

    if (old_slots != NULL) {
        for (size_t i = 0; i < old_cap; ++i) {
            uintptr_t cur = old_slots[i].key;
            if (cur != REWIND_SLOT_EMPTY && cur != REWIND_SLOT_TOMBSTONE) {
                free(old_slots[i].bitmap);
#if PY_VERSION_HEX < 0x030C0000
                if (old_slots[i].weakref != NULL && Py_IsInitialized()) {
                    Py_DECREF(old_slots[i].weakref);
                }
#endif
            }
        }
        free(old_slots);
    }
}

static int table_lookup_action(BitmapTableCore *tbl, uintptr_t key, Py_ssize_t offset) {
    if (offset < 0 || key == REWIND_SLOT_EMPTY || key == REWIND_SLOT_TOMBSTONE) {
        return REWIND_ACTION_DISABLE;
    }
    tbl_lock(tbl);
    if (tbl->cap == 0u || tbl->count == 0u) {
        tbl_unlock(tbl);
        return REWIND_ACTION_DISABLE;
    }
    size_t mask = tbl->cap - 1u;
    size_t idx = hash_ptr(key, mask);
    for (;;) {
        uintptr_t cur = tbl->slots[idx].key;
        if (cur == key) {
#if PY_VERSION_HEX < 0x030C0000
            if (tbl->slots[idx].weakref == NULL ||
                PyWeakref_GET_OBJECT(tbl->slots[idx].weakref) != (PyObject *)key) {
                uint8_t *stale_bm = tbl->slots[idx].bitmap;
                PyObject *stale_wr = tbl->slots[idx].weakref;
                tbl->slots[idx].bitmap = NULL;
                tbl->slots[idx].bitmap_len = 0u;
                tbl->slots[idx].code_words = 0u;
                tbl->slots[idx].weakref = NULL;
                tbl->slots[idx].key = REWIND_SLOT_TOMBSTONE;
                tbl->count -= 1u;
                tbl_unlock(tbl);
                free(stale_bm);
                if (stale_wr != NULL && Py_IsInitialized()) {
                    Py_DECREF(stale_wr);
                }
                return REWIND_ACTION_DISABLE;
            }
#endif
            size_t word_idx = ((size_t)offset) >> 1;
            int action = REWIND_ACTION_DISABLE;
            if (word_idx < tbl->slots[idx].code_words) {
                size_t byte_idx = word_idx >> 2;
                if (byte_idx < tbl->slots[idx].bitmap_len && tbl->slots[idx].bitmap != NULL) {
                    uint8_t shift = (uint8_t)((word_idx & 3u) << 1);
                    action = (int)((tbl->slots[idx].bitmap[byte_idx] >> shift) & 0x3u);
                }
            }
            tbl_unlock(tbl);
            return action;
        }
        if (cur == REWIND_SLOT_EMPTY) {
            tbl_unlock(tbl);
            return REWIND_ACTION_DISABLE;
        }
        idx = (idx + 1u) & mask;
    }
}

#if PY_VERSION_HEX >= 0x030C0000
static int rewind_code_watcher(PyCodeEvent event, PyCodeObject *co) {
    if (event == PY_CODE_EVENT_DESTROY) {
        uintptr_t key = (uintptr_t)co;
        registry_lock();
        for (BitmapTableCore *tbl = g_all_tables_head; tbl != NULL; tbl = tbl->reg_next) {
            table_delete(tbl, key);
        }
        registry_unlock();
    }
    return 0;
}
#endif

static int parse_u64_arg(PyObject *obj, uint64_t *out) {
    unsigned long long val = PyLong_AsUnsignedLongLong(obj);
    if (val == (unsigned long long)-1 && PyErr_Occurred()) {
        return -1;
    }
    *out = (uint64_t)val;
    return 0;
}

static int parse_u32_arg(PyObject *obj, uint32_t *out) {
    unsigned long val = PyLong_AsUnsignedLong(obj);
    if (val == (unsigned long)-1 && PyErr_Occurred()) {
        return -1;
    }
    *out = (uint32_t)val;
    return 0;
}

static int parse_optional_expected_session_id(
    PyObject *slot,
    int *has_expected,
    uint64_t *expected_sid
) {
    if (slot == NULL || slot == Py_None) {
        *has_expected = 0;
        *expected_sid = 0u;
        return 0;
    }
    if (parse_u64_arg(slot, expected_sid) < 0) {
        return -1;
    }
    *has_expected = 1;
    return 0;
}

static PyObject *make_event_tuple(const RewindMemEvent *ev) {
    PyObject *tup = PyTuple_New(8);
    if (tup == NULL) {
        return NULL;
    }
    PyObject *v0 = PyLong_FromUnsignedLongLong((unsigned long long)ev->obj_id);
    PyObject *v1 = PyLong_FromUnsignedLongLong((unsigned long long)ev->key_hash);
    PyObject *v2 = PyLong_FromUnsignedLong((unsigned long)ev->tid);
    PyObject *v3 = PyLong_FromUnsignedLong((unsigned long)ev->step);
    PyObject *v4 = PyLong_FromUnsignedLong((unsigned long)ev->code_id_low);
    PyObject *v5 = PyLong_FromUnsignedLong((unsigned long)ev->offset);
    PyObject *v6 = PyLong_FromUnsignedLong((unsigned long)ev->kind);
    PyObject *v7 = PyLong_FromUnsignedLong((unsigned long)ev->flags);
    if (v0 == NULL || v1 == NULL || v2 == NULL || v3 == NULL ||
        v4 == NULL || v5 == NULL || v6 == NULL || v7 == NULL) {
        Py_XDECREF(v0);
        Py_XDECREF(v1);
        Py_XDECREF(v2);
        Py_XDECREF(v3);
        Py_XDECREF(v4);
        Py_XDECREF(v5);
        Py_XDECREF(v6);
        Py_XDECREF(v7);
        Py_DECREF(tup);
        return NULL;
    }
    PyTuple_SET_ITEM(tup, 0, v0);
    PyTuple_SET_ITEM(tup, 1, v1);
    PyTuple_SET_ITEM(tup, 2, v2);
    PyTuple_SET_ITEM(tup, 3, v3);
    PyTuple_SET_ITEM(tup, 4, v4);
    PyTuple_SET_ITEM(tup, 5, v5);
    PyTuple_SET_ITEM(tup, 6, v6);
    PyTuple_SET_ITEM(tup, 7, v7);
    return tup;
}

static int resolve_kw_slots(
    PyObject *const *args,
    Py_ssize_t nargs,
    PyObject *kwnames,
    const char *const *kw_list,
    Py_ssize_t total_params,
    Py_ssize_t min_required,
    PyObject **out_slots,
    const char *fn_name
) {
    if (nargs > total_params) {
        PyErr_Format(
            PyExc_TypeError,
            "%s() takes at most %zd positional arguments (%zd given)",
            fn_name,
            total_params,
            nargs
        );
        return -1;
    }
    for (Py_ssize_t i = 0; i < total_params; ++i) {
        out_slots[i] = (i < nargs) ? args[i] : NULL;
    }
    if (kwnames != NULL) {
        Py_ssize_t nkw = PyTuple_GET_SIZE(kwnames);
        for (Py_ssize_t k = 0; k < nkw; ++k) {
            PyObject *kw_obj = PyTuple_GET_ITEM(kwnames, k);
            if (!PyUnicode_Check(kw_obj)) {
                PyErr_SetString(PyExc_TypeError, "keywords must be strings");
                return -1;
            }
            Py_ssize_t match_idx = -1;
            for (Py_ssize_t j = 0; j < total_params; ++j) {
                int cmp = PyUnicode_CompareWithASCIIString(kw_obj, kw_list[j]);
                if (cmp == 0) {
                    match_idx = j;
                    break;
                }
                if (cmp == -1 && PyErr_Occurred()) {
                    return -1;
                }
            }
            if (match_idx < 0) {
                PyErr_Format(
                    PyExc_TypeError,
                    "%s() got an unexpected keyword argument '%U'",
                    fn_name,
                    kw_obj
                );
                return -1;
            }
            if (out_slots[match_idx] != NULL) {
                PyErr_Format(
                    PyExc_TypeError,
                    "%s() got multiple values for argument '%s'",
                    fn_name,
                    kw_list[match_idx]
                );
                return -1;
            }
            out_slots[match_idx] = args[nargs + k];
        }
    }
    for (Py_ssize_t i = 0; i < min_required; ++i) {
        if (out_slots[i] == NULL) {
            PyErr_Format(
                PyExc_TypeError,
                "%s() missing required argument: '%s'",
                fn_name,
                kw_list[i]
            );
            return -1;
        }
    }
    return 0;
}

typedef struct {
    PyObject_HEAD
    BitmapTableCore *core;
} RewindBitmapTableObject;

static PyTypeObject RewindBitmapTableType;

typedef struct {
    PyObject_HEAD
    vectorcallfunc vectorcall;
    PyObject *table_obj;
    BitmapTableCore *core;
} RewindActionLookupObject;

static PyObject *table_set_from_py_args(
    BitmapTableCore *tbl,
    PyObject *const *args,
    Py_ssize_t nargs
) {
    if (nargs != 2) {
        PyErr_Format(PyExc_TypeError, "set_code_bitmap() takes exactly 2 arguments (%zd given)", nargs);
        return NULL;
    }
    if (!PyCode_Check(args[0])) {
        PyErr_SetString(PyExc_TypeError, "set_code_bitmap() first argument must be a code object");
        return NULL;
    }
    Py_buffer view;
    if (PyObject_GetBuffer(args[1], &view, PyBUF_SIMPLE) < 0) {
        return NULL;
    }
#if PY_VERSION_HEX >= 0x030B0000
    PyObject *co_code = PyCode_GetCode((PyCodeObject *)args[0]);
#else
    PyObject *co_code = PyObject_GetAttrString(args[0], "co_code");
#endif
    if (co_code == NULL) {
        PyBuffer_Release(&view);
        return NULL;
    }
    if (!PyBytes_Check(co_code)) {
        Py_DECREF(co_code);
        PyBuffer_Release(&view);
        PyErr_SetString(PyExc_TypeError, "code.co_code must be bytes");
        return NULL;
    }
    size_t code_words = (size_t)PyBytes_GET_SIZE(co_code) >> 1;
    Py_DECREF(co_code);

    int rc = table_set(
        tbl,
        (uintptr_t)args[0],
        args[0],
        (const uint8_t *)view.buf,
        (size_t)view.len,
        code_words
    );
    PyBuffer_Release(&view);
    if (rc == -2) {
        return NULL;
    }
    if (rc < 0) {
        return PyErr_NoMemory();
    }
    Py_RETURN_NONE;
}

static PyObject *table_lookup_from_py_args(
    BitmapTableCore *tbl,
    PyObject *const *args,
    Py_ssize_t nargs
) {
    if (nargs != 2) {
        PyErr_Format(PyExc_TypeError, "lookup_action() takes exactly 2 arguments (%zd given)", nargs);
        return NULL;
    }
    Py_ssize_t offset = PyLong_AsSsize_t(args[1]);
    if (offset == -1 && PyErr_Occurred()) {
        return NULL;
    }
    int action = table_lookup_action(tbl, (uintptr_t)args[0], offset);
    return PyLong_FromLong((long)action);
}

static PyObject *rewind_bitmap_table_new(
    PyTypeObject *type,
    PyObject *args,
    PyObject *kwds
) {
    (void)args;
    (void)kwds;
    RewindBitmapTableObject *self = (RewindBitmapTableObject *)type->tp_alloc(type, 0);
    if (self == NULL) {
        return NULL;
    }
    BitmapTableCore *core = (BitmapTableCore *)calloc(1u, sizeof(BitmapTableCore));
    if (core == NULL) {
        Py_DECREF(self);
        return PyErr_NoMemory();
    }
#ifndef __STDC_NO_ATOMICS__
    atomic_flag_clear_explicit(&core->lock, memory_order_relaxed);
#endif
    watcher_lock();
#if PY_VERSION_HEX >= 0x030C0000
    if (ensure_code_watcher_locked() < 0) {
        watcher_unlock();
        free(core);
        Py_DECREF(self);
        return NULL;
    }
#endif
    registry_lock();
    table_registry_add_locked(core);
    g_active_table_count++;
    registry_unlock();
    watcher_unlock();
    self->core = core;
    return (PyObject *)self;
}

static void rewind_bitmap_table_dealloc(RewindBitmapTableObject *self) {
    if (self->core != NULL) {
        watcher_lock();
        registry_lock();
        table_registry_remove_locked(self->core);
        if (g_active_table_count > 0u) {
            --g_active_table_count;
        }
#if PY_VERSION_HEX >= 0x030C0000
        int wid = -1;
        if (g_active_module_count == 0 && g_active_table_count == 0u && g_code_watcher_id >= 0) {
            wid = g_code_watcher_id;
            g_code_watcher_id = -1;
        }
#endif
        registry_unlock();
#if PY_VERSION_HEX >= 0x030C0000
        if (wid >= 0 && Py_IsInitialized()) {
            PyCode_ClearWatcher(wid);
        }
#endif
        watcher_unlock();
        table_clear_all(self->core, 1);
        free(self->core);
        self->core = NULL;
    }
    Py_TYPE(self)->tp_free((PyObject *)self);
}

static PyObject *rewind_bitmap_table_set_code_bitmap(
    PyObject *self_obj,
    PyObject *const *args,
    Py_ssize_t nargs
) {
    RewindBitmapTableObject *self = (RewindBitmapTableObject *)self_obj;
    if (self->core == NULL) {
        PyErr_SetString(PyExc_RuntimeError, "RewindBitmapTable has been closed");
        return NULL;
    }
    return table_set_from_py_args(self->core, args, nargs);
}

static PyObject *rewind_bitmap_table_clear_code_bitmap(
    PyObject *self_obj,
    PyObject *const *args,
    Py_ssize_t nargs
) {
    RewindBitmapTableObject *self = (RewindBitmapTableObject *)self_obj;
    if (self->core == NULL) {
        PyErr_SetString(PyExc_RuntimeError, "RewindBitmapTable has been closed");
        return NULL;
    }
    if (nargs != 1) {
        PyErr_Format(PyExc_TypeError, "clear_code_bitmap() takes exactly 1 argument (%zd given)", nargs);
        return NULL;
    }
    table_delete(self->core, (uintptr_t)args[0]);
    Py_RETURN_NONE;
}

static PyObject *rewind_bitmap_table_clear_all_bitmaps(PyObject *self_obj, PyObject *ignored) {
    (void)ignored;
    RewindBitmapTableObject *self = (RewindBitmapTableObject *)self_obj;
    if (self->core == NULL) {
        PyErr_SetString(PyExc_RuntimeError, "RewindBitmapTable has been closed");
        return NULL;
    }
    table_clear_all(self->core, 0);
    Py_RETURN_NONE;
}

static PyObject *rewind_bitmap_table_lookup_action(
    PyObject *self_obj,
    PyObject *const *args,
    Py_ssize_t nargs
) {
    RewindBitmapTableObject *self = (RewindBitmapTableObject *)self_obj;
    if (self->core == NULL) {
        PyErr_SetString(PyExc_RuntimeError, "RewindBitmapTable has been closed");
        return NULL;
    }
    return table_lookup_from_py_args(self->core, args, nargs);
}

static PyMethodDef rewind_bitmap_table_methods[] = {
    {
        "set_code_bitmap",
        (PyCFunction)(void (*)(void))rewind_bitmap_table_set_code_bitmap,
        METH_FASTCALL,
        "Store or replace the 2-bit action bitmap for a code object in this table.",
    },
    {
        "clear_code_bitmap",
        (PyCFunction)(void (*)(void))rewind_bitmap_table_clear_code_bitmap,
        METH_FASTCALL,
        "Remove the action bitmap entry for a code object in this table.",
    },
    {
        "clear_all_bitmaps",
        rewind_bitmap_table_clear_all_bitmaps,
        METH_NOARGS,
        "Clear all registered code action bitmaps in this table.",
    },
    {
        "lookup_action",
        (PyCFunction)(void (*)(void))rewind_bitmap_table_lookup_action,
        METH_FASTCALL,
        "Look up the 2-bit action (0..3) for (code, offset) in this table.",
    },
    {NULL, NULL, 0, NULL},
};

static PyTypeObject RewindBitmapTableType = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "rewindpy._native.RewindBitmapTable",
    .tp_basicsize = sizeof(RewindBitmapTableObject),
    .tp_itemsize = 0,
    .tp_dealloc = (destructor)rewind_bitmap_table_dealloc,
    .tp_flags = Py_TPFLAGS_DEFAULT,
    .tp_doc = "Instance-owned 2-bit code action bitmap table.",
    .tp_methods = rewind_bitmap_table_methods,
    .tp_new = rewind_bitmap_table_new,
};

static PyObject *rewind_action_lookup_vectorcall(
    PyObject *callable,
    PyObject *const *args,
    size_t nargsf,
    PyObject *kwnames
) {
    if (kwnames != NULL && PyTuple_GET_SIZE(kwnames) > 0) {
        PyErr_SetString(PyExc_TypeError, "RewindActionLookup() takes no keyword arguments");
        return NULL;
    }
    Py_ssize_t nargs = PyVectorcall_NARGS(nargsf);
    if (nargs != 2) {
        PyErr_Format(
            PyExc_TypeError,
            "RewindActionLookup() takes exactly 2 arguments (%zd given)",
            nargs
        );
        return NULL;
    }
    Py_ssize_t offset = PyLong_AsSsize_t(args[1]);
    if (offset == -1 && PyErr_Occurred()) {
        return NULL;
    }
    RewindActionLookupObject *lookup = (RewindActionLookupObject *)callable;
    BitmapTableCore *tbl = lookup->core != NULL ? lookup->core : &g_default_table;
    int action = table_lookup_action(tbl, (uintptr_t)args[0], offset);
    return PyLong_FromLong((long)action);
}

static void rewind_action_lookup_dealloc(RewindActionLookupObject *self) {
    self->core = NULL;
    Py_CLEAR(self->table_obj);
    Py_TYPE(self)->tp_free((PyObject *)self);
}

static PyObject *rewind_action_lookup_new(
    PyTypeObject *type,
    PyObject *args,
    PyObject *kwds
) {
    if (kwds != NULL && PyDict_GET_SIZE(kwds) > 0) {
        PyErr_SetString(PyExc_TypeError, "RewindActionLookup() takes no keyword arguments");
        return NULL;
    }
    Py_ssize_t nargs = PyTuple_GET_SIZE(args);
    if (nargs > 1) {
        PyErr_Format(
            PyExc_TypeError,
            "RewindActionLookup() takes at most 1 argument (%zd given)",
            nargs
        );
        return NULL;
    }
    PyObject *table_arg = NULL;
    BitmapTableCore *core = &g_default_table;
    if (nargs == 1) {
        table_arg = PyTuple_GET_ITEM(args, 0);
        if (table_arg == Py_None) {
            table_arg = NULL;
        } else if (PyObject_TypeCheck(table_arg, &RewindBitmapTableType)) {
            core = ((RewindBitmapTableObject *)table_arg)->core;
            if (core == NULL) {
                PyErr_SetString(PyExc_RuntimeError, "RewindBitmapTable has been closed");
                return NULL;
            }
        } else {
            PyErr_SetString(
                PyExc_TypeError,
                "RewindActionLookup() optional argument must be a RewindBitmapTable"
            );
            return NULL;
        }
    }
    RewindActionLookupObject *self = (RewindActionLookupObject *)type->tp_alloc(type, 0);
    if (self != NULL) {
        self->vectorcall = rewind_action_lookup_vectorcall;
        Py_XINCREF(table_arg);
        self->table_obj = table_arg;
        self->core = core;
    }
    return (PyObject *)self;
}

static PyTypeObject RewindActionLookupType = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "rewindpy._native.RewindActionLookup",
    .tp_basicsize = sizeof(RewindActionLookupObject),
    .tp_itemsize = 0,
    .tp_dealloc = (destructor)rewind_action_lookup_dealloc,
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_HAVE_VECTORCALL,
    .tp_doc = "Vectorcall fast-path callable for (code, offset) -> action (0..3).",
    .tp_vectorcall_offset = (Py_ssize_t)offsetof(RewindActionLookupObject, vectorcall),
    .tp_call = PyVectorcall_Call,
    .tp_new = rewind_action_lookup_new,
};

static PyObject *py_set_code_bitmap(PyObject *self, PyObject *const *args, Py_ssize_t nargs) {
    (void)self;
    return table_set_from_py_args(&g_default_table, args, nargs);
}

static PyObject *py_clear_code_bitmap(PyObject *self, PyObject *const *args, Py_ssize_t nargs) {
    (void)self;
    if (nargs != 1) {
        PyErr_Format(PyExc_TypeError, "clear_code_bitmap() takes exactly 1 argument (%zd given)", nargs);
        return NULL;
    }
    table_delete(&g_default_table, (uintptr_t)args[0]);
    Py_RETURN_NONE;
}

static PyObject *py_clear_all_bitmaps(PyObject *self, PyObject *ignored) {
    (void)self;
    (void)ignored;
    table_clear_all(&g_default_table, 0);
    Py_RETURN_NONE;
}

static PyObject *py_lookup_action(PyObject *self, PyObject *const *args, Py_ssize_t nargs) {
    (void)self;
    return table_lookup_from_py_args(&g_default_table, args, nargs);
}

static PyObject *py_record_mem_event(
    PyObject *self,
    PyObject *const *args,
    Py_ssize_t nargs,
    PyObject *kwnames
) {
    (void)self;
    static const char *const kw_names[] = {
        "obj_id",
        "key_hash",
        "tid",
        "step",
        "code_id",
        "offset",
        "kind",
        "flags",
        "expected_session_id",
    };
    PyObject *slots[9];
    if (resolve_kw_slots(args, nargs, kwnames, kw_names, 9, 7, slots, "record_mem_event") < 0) {
        return NULL;
    }

    uint64_t obj_id = 0;
    uint64_t key_hash = 0;
    uint32_t tid = 0;
    uint32_t step = 0;
    uint64_t code_id = 0;
    uint32_t offset = 0;
    uint32_t kind = 0;
    uint32_t flags = 0;
    int has_expected = 0;
    uint64_t expected_sid = 0;

    if (parse_u64_arg(slots[0], &obj_id) < 0 ||
        parse_u64_arg(slots[1], &key_hash) < 0 ||
        parse_u32_arg(slots[2], &tid) < 0 ||
        parse_u32_arg(slots[3], &step) < 0 ||
        parse_u64_arg(slots[4], &code_id) < 0 ||
        parse_u32_arg(slots[5], &offset) < 0 ||
        parse_u32_arg(slots[6], &kind) < 0) {
        return NULL;
    }
    if (slots[7] != NULL && parse_u32_arg(slots[7], &flags) < 0) {
        return NULL;
    }
    if (parse_optional_expected_session_id(slots[8], &has_expected, &expected_sid) < 0) {
        return NULL;
    }

    uint64_t gen = 0;
    uint64_t seq = 0;
    for (;;) {
        cursor_lock();
        if (has_expected &&
            atomic_load_explicit(&g_ring_session_id, memory_order_relaxed) != expected_sid) {
            cursor_unlock();
            Py_RETURN_NONE;
        }
        gen = atomic_load_explicit(&g_ring_gen, memory_order_relaxed);
        if ((gen & 1u) == 0u) {
            seq = atomic_load_explicit(&g_ring_write_seq, memory_order_relaxed);
            atomic_store_explicit(&g_ring_write_seq, seq + 1u, memory_order_relaxed);
            cursor_unlock();
            break;
        }
        cursor_unlock();
        cpu_pause();
    }

    size_t idx = (size_t)(seq & REWIND_RING_MASK);
    uint64_t committed_stamp = (seq + 1u) * 2u;

    slot_lock(idx);
    if (atomic_load_explicit(&g_ring_gen, memory_order_acquire) == gen) {
        uint64_t prev = atomic_load_explicit(&g_ring_slot_seq[idx], memory_order_relaxed);
        if (prev < committed_stamp) {
            g_ring[idx].obj_id = obj_id;
            g_ring[idx].key_hash = key_hash;
            g_ring[idx].tid = tid;
            g_ring[idx].step = step;
            g_ring[idx].code_id_low = (uint32_t)(code_id & 0xFFFFFFFFu);
            g_ring[idx].offset = (uint16_t)(offset & 0xFFFFu);
            g_ring[idx].kind = (uint8_t)(kind & 0xFFu);
            g_ring[idx].flags = (uint8_t)(flags & 0xFFu);
            atomic_store_explicit(&g_ring_slot_seq[idx], committed_stamp, memory_order_relaxed);
        }
    }
    slot_unlock(idx);
    return PyLong_FromUnsignedLongLong((unsigned long long)seq);
}

static PyObject *py_drain_events(
    PyObject *self,
    PyObject *const *args,
    Py_ssize_t nargs,
    PyObject *kwnames
) {
    (void)self;
    static const char *const kw_names[] = {"max_events", "expected_session_id"};
    PyObject *slots[2];
    if (resolve_kw_slots(args, nargs, kwnames, kw_names, 2, 0, slots, "drain_events") < 0) {
        return NULL;
    }

    Py_ssize_t max_events = 0;
    if (slots[0] != NULL) {
        max_events = PyLong_AsSsize_t(slots[0]);
        if (max_events == -1 && PyErr_Occurred()) {
            return NULL;
        }
    }
    int has_expected = 0;
    uint64_t expected_sid = 0;
    if (parse_optional_expected_session_id(slots[1], &has_expected, &expected_sid) < 0) {
        return NULL;
    }

    for (;;) {
        /* Phase 1: snapshot records under short spinlock, without Python allocations. */
        drain_lock();
        cursor_lock();
        if (has_expected &&
            atomic_load_explicit(&g_ring_session_id, memory_order_relaxed) != expected_sid) {
            cursor_unlock();
            drain_unlock();
            Py_RETURN_NONE;
        }
        uint64_t gen = atomic_load_explicit(&g_ring_gen, memory_order_relaxed);
        if ((gen & 1u) != 0u) {
            cursor_unlock();
            drain_unlock();
            return PyList_New(0);
        }
        uint64_t w = atomic_load_explicit(&g_ring_write_seq, memory_order_relaxed);
        uint64_t r = atomic_load_explicit(&g_ring_read_seq, memory_order_relaxed);
        cursor_unlock();

        if (w <= r) {
            drain_unlock();
            return PyList_New(0);
        }
        if (w - r > REWIND_RING_CAPACITY) {
            r = w - REWIND_RING_CAPACITY;
        }
        uint64_t count = w - r;
        if (max_events > 0 && (uint64_t)max_events < count) {
            count = (uint64_t)max_events;
        }

        RewindDrainItem stack_buf[256];
        RewindDrainItem *items_buf = stack_buf;
        if (count > 256u) {
            items_buf = (RewindDrainItem *)malloc((size_t)count * sizeof(RewindDrainItem));
            if (items_buf == NULL) {
                drain_unlock();
                return PyErr_NoMemory();
            }
        }

        uint64_t consumed = 0;
        size_t out_count = 0;
        int gen_aborted = 0;
        for (uint64_t k = 0; k < count; ++k) {
            uint64_t s = r + k;
            size_t idx = (size_t)(s & REWIND_RING_MASK);
            uint64_t expected = (s + 1u) * 2u;

            slot_lock(idx);
            if (atomic_load_explicit(&g_ring_gen, memory_order_acquire) != gen) {
                slot_unlock(idx);
                gen_aborted = 1;
                break;
            }
            uint64_t slot_seq = atomic_load_explicit(&g_ring_slot_seq[idx], memory_order_relaxed);
            if (slot_seq < expected) {
                slot_unlock(idx);
                break;
            }
            consumed = k + 1u;
            if (slot_seq != expected) {
                slot_unlock(idx);
                continue;
            }
            items_buf[out_count].seq = s;
            items_buf[out_count].ev = g_ring[idx];
            out_count += 1u;
            slot_unlock(idx);
        }
        uint64_t target_r = r + consumed;
        drain_unlock();

        if (gen_aborted) {
            if (items_buf != stack_buf) {
                free(items_buf);
            }
            if (has_expected) {
                cursor_lock();
                int mismatch =
                    atomic_load_explicit(&g_ring_session_id, memory_order_relaxed) != expected_sid;
                cursor_unlock();
                if (mismatch) {
                    Py_RETURN_NONE;
                }
            }
            return PyList_New(0);
        }

        /* Phase 2: allocate Python list and tuples without holding any spinlock. */
        PyObject *list = PyList_New((Py_ssize_t)out_count);
        if (list == NULL) {
            if (items_buf != stack_buf) {
                free(items_buf);
            }
            return NULL;
        }
        for (size_t i = 0; i < out_count; ++i) {
            PyObject *tup = make_event_tuple(&items_buf[i].ev);
            if (tup == NULL) {
                Py_DECREF(list);
                if (items_buf != stack_buf) {
                    free(items_buf);
                }
                return NULL;
            }
            PyList_SET_ITEM(list, (Py_ssize_t)i, tup);
        }

        if (consumed == 0u) {
            if (items_buf != stack_buf) {
                free(items_buf);
            }
            return list;
        }

        /* Phase 3: commit g_ring_read_seq only after all Python allocations succeed. */
        uint64_t window_start = r;
        size_t buf_offset = 0u;
        for (;;) {
            drain_lock();
            cursor_lock();
            if (has_expected &&
                atomic_load_explicit(&g_ring_session_id, memory_order_relaxed) != expected_sid) {
                cursor_unlock();
                drain_unlock();
                if (items_buf != stack_buf) {
                    free(items_buf);
                }
                Py_DECREF(list);
                Py_RETURN_NONE;
            }
            uint64_t cur_gen = atomic_load_explicit(&g_ring_gen, memory_order_relaxed);
            if (cur_gen != gen) {
                cursor_unlock();
                drain_unlock();
                if (items_buf != stack_buf) {
                    free(items_buf);
                }
                Py_DECREF(list);
                return PyList_New(0);
            }
            uint64_t cur_r = atomic_load_explicit(&g_ring_read_seq, memory_order_relaxed);
            if (cur_r <= window_start) {
                atomic_store_explicit(&g_ring_read_seq, target_r, memory_order_relaxed);
                cursor_unlock();
                drain_unlock();
                if (items_buf != stack_buf) {
                    free(items_buf);
                }
                return list;
            }
            if (cur_r < target_r) {
                size_t keep = buf_offset;
                while (keep < out_count && items_buf[keep].seq < cur_r) {
                    keep += 1u;
                }
                cursor_unlock();
                drain_unlock();
                PyObject *sliced = PyList_GetSlice(
                    list,
                    (Py_ssize_t)(keep - buf_offset),
                    PyList_GET_SIZE(list)
                );
                if (sliced == NULL) {
                    if (items_buf != stack_buf) {
                        free(items_buf);
                    }
                    Py_DECREF(list);
                    return NULL;
                }
                Py_DECREF(list);
                list = sliced;
                buf_offset = keep;
                window_start = cur_r;
                continue;
            }
            uint64_t cur_w = atomic_load_explicit(&g_ring_write_seq, memory_order_relaxed);
            cursor_unlock();
            drain_unlock();
            if (items_buf != stack_buf) {
                free(items_buf);
            }
            Py_DECREF(list);
            if (cur_w <= cur_r) {
                return PyList_New(0);
            }
            break;
        }
    }
}

static PyObject *py_peek_events(
    PyObject *self,
    PyObject *const *args,
    Py_ssize_t nargs,
    PyObject *kwnames
) {
    (void)self;
    static const char *const kw_names[] = {"limit", "expected_session_id"};
    PyObject *slots[2];
    if (resolve_kw_slots(args, nargs, kwnames, kw_names, 2, 0, slots, "peek_events") < 0) {
        return NULL;
    }

    Py_ssize_t limit = 256;
    if (slots[0] != NULL) {
        limit = PyLong_AsSsize_t(slots[0]);
        if (limit == -1 && PyErr_Occurred()) {
            return NULL;
        }
    }
    int has_expected = 0;
    uint64_t expected_sid = 0;
    if (parse_optional_expected_session_id(slots[1], &has_expected, &expected_sid) < 0) {
        return NULL;
    }

    cursor_lock();
    if (has_expected &&
        atomic_load_explicit(&g_ring_session_id, memory_order_relaxed) != expected_sid) {
        cursor_unlock();
        Py_RETURN_NONE;
    }
    if (limit <= 0) {
        cursor_unlock();
        return PyList_New(0);
    }
    uint64_t gen = atomic_load_explicit(&g_ring_gen, memory_order_relaxed);
    if ((gen & 1u) != 0u) {
        cursor_unlock();
        return PyList_New(0);
    }
    uint64_t w = atomic_load_explicit(&g_ring_write_seq, memory_order_relaxed);
    uint64_t r = atomic_load_explicit(&g_ring_read_seq, memory_order_relaxed);
    cursor_unlock();

    PyObject *list = PyList_New(0);
    if (list == NULL) {
        return NULL;
    }
    if (w <= r) {
        return list;
    }

    uint64_t avail_start = (w > REWIND_RING_CAPACITY) ? (w - REWIND_RING_CAPACITY) : 0u;
    uint64_t start = (r > avail_start) ? r : avail_start;
    uint64_t avail = w - start;
    if ((uint64_t)limit < avail) {
        start = w - (uint64_t)limit;
    }

    for (uint64_t s = start; s < w; ++s) {
        size_t idx = (size_t)(s & REWIND_RING_MASK);
        uint64_t expected = (s + 1u) * 2u;

        slot_lock(idx);
        if (atomic_load_explicit(&g_ring_gen, memory_order_acquire) != gen) {
            slot_unlock(idx);
            if (has_expected) {
                cursor_lock();
                int mismatch =
                    atomic_load_explicit(&g_ring_session_id, memory_order_relaxed) != expected_sid;
                cursor_unlock();
                if (mismatch) {
                    Py_DECREF(list);
                    Py_RETURN_NONE;
                }
            }
            break;
        }
        uint64_t slot_seq = atomic_load_explicit(&g_ring_slot_seq[idx], memory_order_relaxed);
        if (slot_seq != expected) {
            slot_unlock(idx);
            continue;
        }
        RewindMemEvent ev = g_ring[idx];
        slot_unlock(idx);

        PyObject *tup = make_event_tuple(&ev);
        if (tup == NULL) {
            Py_DECREF(list);
            return NULL;
        }
        int rc = PyList_Append(list, tup);
        Py_DECREF(tup);
        if (rc < 0) {
            Py_DECREF(list);
            return NULL;
        }
    }

    return list;
}

static uint64_t clear_ring_checked_impl(
    int bump_session,
    int has_expected,
    uint64_t expected_sid,
    int *did_clear
) {
    clear_lock();
    drain_lock();
    cursor_lock();
    uint64_t sid = atomic_load_explicit(&g_ring_session_id, memory_order_relaxed);
    if (has_expected && sid != expected_sid) {
        cursor_unlock();
        drain_unlock();
        clear_unlock();
        if (did_clear != NULL) {
            *did_clear = 0;
        }
        return sid;
    }
    uint64_t base_gen = atomic_load_explicit(&g_ring_gen, memory_order_relaxed);
    atomic_store_explicit(&g_ring_gen, base_gen + 1u, memory_order_release);
    atomic_store_explicit(&g_ring_write_seq, 0u, memory_order_relaxed);
    atomic_store_explicit(&g_ring_read_seq, 0u, memory_order_relaxed);
    if (bump_session) {
        sid += 1u;
        atomic_store_explicit(&g_ring_session_id, sid, memory_order_relaxed);
    }
    cursor_unlock();

    for (size_t i = 0; i < REWIND_RING_CAPACITY; ++i) {
        slot_lock(i);
        atomic_store_explicit(&g_ring_slot_seq[i], 0u, memory_order_relaxed);
        memset(&g_ring[i], 0, sizeof(RewindMemEvent));
        slot_unlock(i);
    }

    cursor_lock();
    atomic_store_explicit(&g_ring_gen, base_gen + 2u, memory_order_release);
    cursor_unlock();
    drain_unlock();
    clear_unlock();
    if (did_clear != NULL) {
        *did_clear = 1;
    }
    return sid;
}

static PyObject *py_clear_ring(
    PyObject *self,
    PyObject *const *args,
    Py_ssize_t nargs,
    PyObject *kwnames
) {
    (void)self;
    static const char *const kw_names[] = {"expected_session_id"};
    PyObject *slots[1];
    if (resolve_kw_slots(args, nargs, kwnames, kw_names, 1, 0, slots, "clear_ring") < 0) {
        return NULL;
    }
    int has_expected = 0;
    uint64_t expected_sid = 0;
    if (parse_optional_expected_session_id(slots[0], &has_expected, &expected_sid) < 0) {
        return NULL;
    }
    int did_clear = 0;
    clear_ring_checked_impl(0, has_expected, expected_sid, &did_clear);
    if (!has_expected) {
        Py_RETURN_NONE;
    }
    if (did_clear) {
        Py_RETURN_TRUE;
    }
    Py_RETURN_FALSE;
}

static PyObject *py_reset_ring(PyObject *self, PyObject *ignored) {
    (void)self;
    (void)ignored;
    int did_clear = 0;
    uint64_t sid = clear_ring_checked_impl(1, 0, 0u, &did_clear);
    return PyLong_FromUnsignedLongLong((unsigned long long)sid);
}

static PyObject *py_ring_session_id(PyObject *self, PyObject *ignored) {
    (void)self;
    (void)ignored;
    cursor_lock();
    uint64_t sid = atomic_load_explicit(&g_ring_session_id, memory_order_acquire);
    cursor_unlock();
    return PyLong_FromUnsignedLongLong((unsigned long long)sid);
}

static PyObject *py_ring_stats(
    PyObject *self,
    PyObject *const *args,
    Py_ssize_t nargs,
    PyObject *kwnames
) {
    (void)self;
    static const char *const kw_names[] = {"expected_session_id"};
    PyObject *slots[1];
    if (resolve_kw_slots(args, nargs, kwnames, kw_names, 1, 0, slots, "ring_stats") < 0) {
        return NULL;
    }
    int has_expected = 0;
    uint64_t expected_sid = 0;
    if (parse_optional_expected_session_id(slots[0], &has_expected, &expected_sid) < 0) {
        return NULL;
    }
    cursor_lock();
    if (has_expected &&
        atomic_load_explicit(&g_ring_session_id, memory_order_relaxed) != expected_sid) {
        cursor_unlock();
        Py_RETURN_NONE;
    }
    uint64_t gen = atomic_load_explicit(&g_ring_gen, memory_order_relaxed);
    uint64_t w = 0u;
    uint64_t r = 0u;
    if ((gen & 1u) == 0u) {
        w = atomic_load_explicit(&g_ring_write_seq, memory_order_relaxed);
        r = atomic_load_explicit(&g_ring_read_seq, memory_order_relaxed);
    }
    cursor_unlock();
    PyObject *v0 = PyLong_FromUnsignedLongLong((unsigned long long)w);
    PyObject *v1 = PyLong_FromUnsignedLongLong((unsigned long long)r);
    PyObject *v2 = PyLong_FromUnsignedLong((unsigned long)REWIND_RING_CAPACITY);
    if (v0 == NULL || v1 == NULL || v2 == NULL) {
        Py_XDECREF(v0);
        Py_XDECREF(v1);
        Py_XDECREF(v2);
        return NULL;
    }
    PyObject *tup = PyTuple_New(3);
    if (tup == NULL) {
        Py_DECREF(v0);
        Py_DECREF(v1);
        Py_DECREF(v2);
        return NULL;
    }
    PyTuple_SET_ITEM(tup, 0, v0);
    PyTuple_SET_ITEM(tup, 1, v1);
    PyTuple_SET_ITEM(tup, 2, v2);
    return tup;
}

static PyObject *py_set_tls_state(
    PyObject *self,
    PyObject *const *args,
    Py_ssize_t nargs,
    PyObject *kwnames
) {
    (void)self;
    static const char *const kw_names[] = {"tid", "step", "in_callback"};
    PyObject *slots[3];
    if (resolve_kw_slots(args, nargs, kwnames, kw_names, 3, 1, slots, "set_tls_state") < 0) {
        return NULL;
    }

    uint32_t tid = 0;
    uint64_t step = 0;
    uint32_t in_callback = 0;

    if (parse_u32_arg(slots[0], &tid) < 0) {
        return NULL;
    }
    if (slots[1] != NULL && parse_u64_arg(slots[1], &step) < 0) {
        return NULL;
    }
    if (slots[2] != NULL && parse_u32_arg(slots[2], &in_callback) < 0) {
        return NULL;
    }

    g_tls.tid = tid;
    g_tls.step = step;
    g_tls.in_callback = in_callback;
    Py_RETURN_NONE;
}

static PyObject *py_get_tls_state(PyObject *self, PyObject *ignored) {
    (void)self;
    (void)ignored;
    PyObject *v0 = PyLong_FromUnsignedLong((unsigned long)g_tls.tid);
    PyObject *v1 = PyLong_FromUnsignedLongLong((unsigned long long)g_tls.step);
    PyObject *v2 = PyLong_FromUnsignedLong((unsigned long)g_tls.in_callback);
    if (v0 == NULL || v1 == NULL || v2 == NULL) {
        Py_XDECREF(v0);
        Py_XDECREF(v1);
        Py_XDECREF(v2);
        return NULL;
    }
    PyObject *tup = PyTuple_New(3);
    if (tup == NULL) {
        Py_DECREF(v0);
        Py_DECREF(v1);
        Py_DECREF(v2);
        return NULL;
    }
    PyTuple_SET_ITEM(tup, 0, v0);
    PyTuple_SET_ITEM(tup, 1, v1);
    PyTuple_SET_ITEM(tup, 2, v2);
    return tup;
}

static PyObject *py_is_native(PyObject *self, PyObject *ignored) {
    (void)self;
    (void)ignored;
    Py_RETURN_TRUE;
}

static PyMethodDef rewindpy_native_methods[] = {
    {
        "set_code_bitmap",
        (PyCFunction)(void (*)(void))py_set_code_bitmap,
        METH_FASTCALL,
        "Register or update a 2-bit action bitmap for a code object.",
    },
    {
        "clear_code_bitmap",
        (PyCFunction)(void (*)(void))py_clear_code_bitmap,
        METH_FASTCALL,
        "Remove the action bitmap entry for a code object.",
    },
    {
        "clear_all_bitmaps",
        py_clear_all_bitmaps,
        METH_NOARGS,
        "Clear all registered code action bitmaps.",
    },
    {
        "lookup_action",
        (PyCFunction)(void (*)(void))py_lookup_action,
        METH_FASTCALL,
        "Look up the 2-bit action (0..3) for (code, offset).",
    },
    {
        "record_mem_event",
        (PyCFunction)(void (*)(void))py_record_mem_event,
        METH_FASTCALL | METH_KEYWORDS,
        "Record a 32-byte memory event into the lock-free ring buffer.",
    },
    {
        "drain_events",
        (PyCFunction)(void (*)(void))py_drain_events,
        METH_FASTCALL | METH_KEYWORDS,
        "Drain up to max_events (0 = all) from the ring buffer.",
    },
    {
        "peek_events",
        (PyCFunction)(void (*)(void))py_peek_events,
        METH_FASTCALL | METH_KEYWORDS,
        "Return up to limit most-recent unread events without advancing read cursor.",
    },
    {
        "clear_ring",
        (PyCFunction)(void (*)(void))py_clear_ring,
        METH_FASTCALL | METH_KEYWORDS,
        "Reset the ring buffer cursors and slots when expected_session_id matches.",
    },
    {
        "reset_ring",
        py_reset_ring,
        METH_NOARGS,
        "Reset the ring buffer cursors/slots and advance session epoch.",
    },
    {
        "ring_session_id",
        py_ring_session_id,
        METH_NOARGS,
        "Return the active native ring buffer session epoch.",
    },
    {
        "ring_stats",
        (PyCFunction)(void (*)(void))py_ring_stats,
        METH_FASTCALL | METH_KEYWORDS,
        "Return (write_seq, read_seq, capacity) when expected_session_id matches.",
    },
    {
        "set_tls_state",
        (PyCFunction)(void (*)(void))py_set_tls_state,
        METH_FASTCALL | METH_KEYWORDS,
        "Set thread-local (tid, step, in_callback) state.",
    },
    {
        "get_tls_state",
        py_get_tls_state,
        METH_NOARGS,
        "Return thread-local (tid, step, in_callback) tuple.",
    },
    {
        "is_native",
        py_is_native,
        METH_NOARGS,
        "Return True indicating the C11 extension is active.",
    },
    {NULL, NULL, 0, NULL},
};

typedef struct {
    int active_registered;
} RewindNativeModuleState;

static int rewindpy_native_exec(PyObject *m) {
#if PY_VERSION_HEX >= 0x03090000
    if (PyInterpreterState_Get() != PyInterpreterState_Main()) {
#else
    if (PyThreadState_Get()->interp != PyInterpreterState_Main()) {
#endif
        PyErr_SetString(
            PyExc_ImportError,
            "rewindpy._native does not support subinterpreters"
        );
        return -1;
    }

    RewindNativeModuleState *st = (RewindNativeModuleState *)PyModule_GetState(m);
    if (st == NULL) {
        PyErr_SetString(PyExc_RuntimeError, "rewindpy._native missing module state");
        return -1;
    }

    if (PyType_Ready(&RewindBitmapTableType) < 0) {
        return -1;
    }
    Py_INCREF(&RewindBitmapTableType);
    if (PyModule_AddObject(m, "RewindBitmapTable", (PyObject *)&RewindBitmapTableType) < 0) {
        Py_DECREF(&RewindBitmapTableType);
        return -1;
    }

    if (PyType_Ready(&RewindActionLookupType) < 0) {
        return -1;
    }
    Py_INCREF(&RewindActionLookupType);
    if (PyModule_AddObject(m, "RewindActionLookup", (PyObject *)&RewindActionLookupType) < 0) {
        Py_DECREF(&RewindActionLookupType);
        return -1;
    }

    if (PyModule_AddIntConstant(m, "ACTION_DISABLE", REWIND_ACTION_DISABLE) < 0 ||
        PyModule_AddIntConstant(m, "ACTION_MEM_TRACE", REWIND_ACTION_MEM_TRACE) < 0 ||
        PyModule_AddIntConstant(m, "ACTION_SHARED_PREEMPT", REWIND_ACTION_SHARED_PREEMPT) < 0 ||
        PyModule_AddIntConstant(m, "ACTION_RMW_COMMIT", REWIND_ACTION_RMW_COMMIT) < 0 ||
        PyModule_AddIntConstant(m, "RING_CAPACITY", (long)REWIND_RING_CAPACITY) < 0 ||
        PyModule_AddIntConstant(m, "EVENT_SIZE", (long)sizeof(RewindMemEvent)) < 0) {
        return -1;
    }

    watcher_lock();
#if PY_VERSION_HEX >= 0x030C0000
    if (ensure_code_watcher_locked() < 0) {
        watcher_unlock();
        return -1;
    }
#endif
    registry_lock();
    table_registry_add_locked(&g_default_table);
    g_active_module_count++;
    st->active_registered = 1;
    registry_unlock();
    watcher_unlock();

    return 0;
}

static void rewindpy_native_free(void *m_void) {
    PyObject *m = (PyObject *)m_void;
    RewindNativeModuleState *st =
        (m != NULL) ? (RewindNativeModuleState *)PyModule_GetState(m) : NULL;
    if (st == NULL || !st->active_registered) {
        return;
    }
    st->active_registered = 0;

    watcher_lock();
    registry_lock();
    if (g_active_module_count > 0) {
        --g_active_module_count;
    }
    int should_cleanup_default = (g_active_module_count == 0);
    if (should_cleanup_default) {
        table_registry_remove_locked(&g_default_table);
    }
#if PY_VERSION_HEX >= 0x030C0000
    int wid = -1;
    if (should_cleanup_default && g_active_table_count == 0u && g_code_watcher_id >= 0) {
        wid = g_code_watcher_id;
        g_code_watcher_id = -1;
    }
#endif
    registry_unlock();
#if PY_VERSION_HEX >= 0x030C0000
    if (wid >= 0 && Py_IsInitialized()) {
        PyCode_ClearWatcher(wid);
    }
#endif
    watcher_unlock();
    if (should_cleanup_default) {
        table_clear_all(&g_default_table, 1);
    }
}

static PyModuleDef_Slot rewindpy_native_slots[] = {
    {Py_mod_exec, (void *)rewindpy_native_exec},
#ifdef Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED
    {Py_mod_multiple_interpreters, Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED},
#endif
#if defined(Py_MOD_GIL_NOT_USED) && !defined(__STDC_NO_ATOMICS__)
    {Py_mod_gil, Py_MOD_GIL_NOT_USED},
#elif defined(Py_MOD_GIL_USED)
    {Py_mod_gil, Py_MOD_GIL_USED},
#endif
    {0, NULL},
};

static struct PyModuleDef rewindpy_native_def = {
    PyModuleDef_HEAD_INIT,
    .m_name = "_native",
    .m_doc = "C11 fast-path action bitmap lookup, TLS state, and 2 MiB memory event ring.",
    .m_size = sizeof(RewindNativeModuleState),
    .m_methods = rewindpy_native_methods,
    .m_slots = rewindpy_native_slots,
    .m_free = rewindpy_native_free,
};

PyMODINIT_FUNC PyInit__native(void) {
    return PyModuleDef_Init(&rewindpy_native_def);
}

PyMODINIT_FUNC PyInit_rewindpy_native(void) {
    return PyInit__native();
}
