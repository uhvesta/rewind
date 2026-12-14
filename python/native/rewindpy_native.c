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
} BitmapSlot;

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
static atomic_flag g_table_lock = ATOMIC_FLAG_INIT;
static atomic_flag g_ring_cursor_lock = ATOMIC_FLAG_INIT;
static atomic_flag g_ring_clear_lock = ATOMIC_FLAG_INIT;
static atomic_flag g_ring_drain_lock = ATOMIC_FLAG_INIT;

static inline void table_lock(void) {
    while (atomic_flag_test_and_set_explicit(&g_table_lock, memory_order_acquire)) {
        cpu_pause();
    }
}

static inline void table_unlock(void) {
    atomic_flag_clear_explicit(&g_table_lock, memory_order_release);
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
static volatile int g_table_lock_flag = 0;
static volatile int g_ring_cursor_lock_flag = 0;
static volatile int g_ring_clear_lock_flag = 0;
static volatile int g_ring_drain_lock_flag = 0;

static inline void table_lock(void) {
    while (g_table_lock_flag) {
        cpu_pause();
    }
    g_table_lock_flag = 1;
}

static inline void table_unlock(void) {
    g_table_lock_flag = 0;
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

static BitmapSlot *g_table = NULL;
static size_t g_table_cap = 0;
static size_t g_table_count = 0;
static size_t g_table_used = 0;
static int g_active_module_count = 0;

#if PY_VERSION_HEX >= 0x030C0000
static int g_code_watcher_id = -1;
#endif

static inline size_t hash_ptr(uintptr_t ptr, size_t mask) {
    uint64_t x = (uint64_t)ptr;
    x ^= x >> 33;
    x *= 0xff51afd7ed558ccdULL;
    x ^= x >> 33;
    x *= 0xc4ceb9fe1a85ec53ULL;
    x ^= x >> 33;
    return (size_t)x & mask;
}

static int table_rehash_locked(size_t new_cap) {
    BitmapSlot *new_table = (BitmapSlot *)calloc(new_cap, sizeof(BitmapSlot));
    if (new_table == NULL) {
        return -1;
    }
    size_t mask = new_cap - 1u;
    size_t live = 0;
    for (size_t i = 0; i < g_table_cap; ++i) {
        uintptr_t k = g_table[i].key;
        if (k != REWIND_SLOT_EMPTY && k != REWIND_SLOT_TOMBSTONE) {
            size_t idx = hash_ptr(k, mask);
            while (new_table[idx].key != REWIND_SLOT_EMPTY) {
                idx = (idx + 1u) & mask;
            }
            new_table[idx] = g_table[i];
            live += 1u;
        }
    }
    free(g_table);
    g_table = new_table;
    g_table_cap = new_cap;
    g_table_count = live;
    g_table_used = live;
    return 0;
}

static int table_set(uintptr_t key, const uint8_t *src, size_t bitmap_len, size_t code_words) {
    uint8_t *copy = NULL;
    if (bitmap_len > 0u) {
        copy = (uint8_t *)malloc(bitmap_len);
        if (copy == NULL) {
            return -1;
        }
        memcpy(copy, src, bitmap_len);
    }

    table_lock();
    if (g_table_cap == 0u) {
        if (table_rehash_locked(REWIND_TABLE_INIT_CAP) < 0) {
            table_unlock();
            free(copy);
            return -1;
        }
    } else if ((g_table_used + 1u) * 10u >= g_table_cap * 7u) {
        size_t next_cap = (g_table_count * 2u >= g_table_cap) ? (g_table_cap * 2u) : g_table_cap;
        if (next_cap < REWIND_TABLE_INIT_CAP) {
            next_cap = REWIND_TABLE_INIT_CAP;
        }
        if (table_rehash_locked(next_cap) < 0) {
            table_unlock();
            free(copy);
            return -1;
        }
    }

    size_t mask = g_table_cap - 1u;
    size_t idx = hash_ptr(key, mask);
    size_t first_tombstone = (size_t)-1;

    for (;;) {
        uintptr_t cur = g_table[idx].key;
        if (cur == key) {
            free(g_table[idx].bitmap);
            g_table[idx].bitmap = copy;
            g_table[idx].bitmap_len = bitmap_len;
            g_table[idx].code_words = code_words;
            table_unlock();
            return 0;
        }
        if (cur == REWIND_SLOT_EMPTY) {
            size_t target = (first_tombstone != (size_t)-1) ? first_tombstone : idx;
            if (g_table[target].key == REWIND_SLOT_EMPTY) {
                g_table_used += 1u;
            }
            g_table[target].key = key;
            g_table[target].bitmap = copy;
            g_table[target].bitmap_len = bitmap_len;
            g_table[target].code_words = code_words;
            g_table_count += 1u;
            table_unlock();
            return 0;
        }
        if (cur == REWIND_SLOT_TOMBSTONE && first_tombstone == (size_t)-1) {
            first_tombstone = idx;
        }
        idx = (idx + 1u) & mask;
    }
}

static void table_delete(uintptr_t key) {
    if (key == REWIND_SLOT_EMPTY || key == REWIND_SLOT_TOMBSTONE) {
        return;
    }
    table_lock();
    if (g_table_cap == 0u || g_table_count == 0u) {
        table_unlock();
        return;
    }
    size_t mask = g_table_cap - 1u;
    size_t idx = hash_ptr(key, mask);
    for (;;) {
        uintptr_t cur = g_table[idx].key;
        if (cur == key) {
            free(g_table[idx].bitmap);
            g_table[idx].bitmap = NULL;
            g_table[idx].bitmap_len = 0u;
            g_table[idx].code_words = 0u;
            g_table[idx].key = REWIND_SLOT_TOMBSTONE;
            g_table_count -= 1u;
            table_unlock();
            return;
        }
        if (cur == REWIND_SLOT_EMPTY) {
            table_unlock();
            return;
        }
        idx = (idx + 1u) & mask;
    }
}

static void table_clear_all(int free_backing) {
    table_lock();
    if (g_table != NULL) {
        for (size_t i = 0; i < g_table_cap; ++i) {
            uintptr_t cur = g_table[i].key;
            if (cur != REWIND_SLOT_EMPTY && cur != REWIND_SLOT_TOMBSTONE) {
                free(g_table[i].bitmap);
            }
            g_table[i].key = REWIND_SLOT_EMPTY;
            g_table[i].bitmap = NULL;
            g_table[i].bitmap_len = 0u;
            g_table[i].code_words = 0u;
        }
        g_table_count = 0u;
        g_table_used = 0u;
        if (free_backing) {
            free(g_table);
            g_table = NULL;
            g_table_cap = 0u;
        }
    }
    table_unlock();
}

static int table_lookup_action(uintptr_t key, Py_ssize_t offset) {
    if (offset < 0 || key == REWIND_SLOT_EMPTY || key == REWIND_SLOT_TOMBSTONE) {
        return REWIND_ACTION_DISABLE;
    }
    table_lock();
    if (g_table_cap == 0u || g_table_count == 0u) {
        table_unlock();
        return REWIND_ACTION_DISABLE;
    }
    size_t mask = g_table_cap - 1u;
    size_t idx = hash_ptr(key, mask);
    for (;;) {
        uintptr_t cur = g_table[idx].key;
        if (cur == key) {
            size_t word_idx = ((size_t)offset) >> 1;
            int action = REWIND_ACTION_DISABLE;
            if (word_idx < g_table[idx].code_words) {
                size_t byte_idx = word_idx >> 2;
                if (byte_idx < g_table[idx].bitmap_len && g_table[idx].bitmap != NULL) {
                    uint8_t shift = (uint8_t)((word_idx & 3u) << 1);
                    action = (int)((g_table[idx].bitmap[byte_idx] >> shift) & 0x3u);
                }
            }
            table_unlock();
            return action;
        }
        if (cur == REWIND_SLOT_EMPTY) {
            table_unlock();
            return REWIND_ACTION_DISABLE;
        }
        idx = (idx + 1u) & mask;
    }
}

#if PY_VERSION_HEX >= 0x030C0000
static int rewind_code_watcher(PyCodeEvent event, PyCodeObject *co) {
    if (event == PY_CODE_EVENT_DESTROY) {
        table_delete((uintptr_t)co);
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
            const char *kw_str = PyUnicode_AsUTF8(kw_obj);
            if (kw_str == NULL) {
                return -1;
            }
            Py_ssize_t match_idx = -1;
            for (Py_ssize_t j = 0; j < total_params; ++j) {
                if (strcmp(kw_str, kw_list[j]) == 0) {
                    match_idx = j;
                    break;
                }
            }
            if (match_idx < 0) {
                PyErr_Format(
                    PyExc_TypeError,
                    "%s() got an unexpected keyword argument '%s'",
                    fn_name,
                    kw_str
                );
                return -1;
            }
            if (out_slots[match_idx] != NULL) {
                PyErr_Format(
                    PyExc_TypeError,
                    "%s() got multiple values for argument '%s'",
                    fn_name,
                    kw_str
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
    vectorcallfunc vectorcall;
} RewindActionLookupObject;

static PyObject *rewind_action_lookup_vectorcall(
    PyObject *callable,
    PyObject *const *args,
    size_t nargsf,
    PyObject *kwnames
) {
    (void)callable;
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
    int action = table_lookup_action((uintptr_t)args[0], offset);
    return PyLong_FromLong((long)action);
}

static PyObject *rewind_action_lookup_new(
    PyTypeObject *type,
    PyObject *args,
    PyObject *kwds
) {
    (void)args;
    (void)kwds;
    RewindActionLookupObject *self = (RewindActionLookupObject *)type->tp_alloc(type, 0);
    if (self != NULL) {
        self->vectorcall = rewind_action_lookup_vectorcall;
    }
    return (PyObject *)self;
}

static PyTypeObject RewindActionLookupType = {
    PyVarObject_HEAD_INIT(NULL, 0)
    .tp_name = "rewindpy._native.RewindActionLookup",
    .tp_basicsize = sizeof(RewindActionLookupObject),
    .tp_itemsize = 0,
    .tp_flags = Py_TPFLAGS_DEFAULT | Py_TPFLAGS_HAVE_VECTORCALL,
    .tp_doc = "Vectorcall fast-path callable for (code, offset) -> action (0..3).",
    .tp_vectorcall_offset = (Py_ssize_t)offsetof(RewindActionLookupObject, vectorcall),
    .tp_call = PyVectorcall_Call,
    .tp_new = rewind_action_lookup_new,
};

static PyObject *py_set_code_bitmap(PyObject *self, PyObject *const *args, Py_ssize_t nargs) {
    (void)self;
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
    PyObject *co_code = PyCode_GetCode((PyCodeObject *)args[0]);
    if (co_code == NULL) {
        PyBuffer_Release(&view);
        return NULL;
    }
    size_t code_words = (size_t)PyBytes_GET_SIZE(co_code) >> 1;
    Py_DECREF(co_code);

    int rc = table_set(
        (uintptr_t)args[0],
        (const uint8_t *)view.buf,
        (size_t)view.len,
        code_words
    );
    PyBuffer_Release(&view);
    if (rc < 0) {
        return PyErr_NoMemory();
    }
    Py_RETURN_NONE;
}

static PyObject *py_clear_code_bitmap(PyObject *self, PyObject *const *args, Py_ssize_t nargs) {
    (void)self;
    if (nargs != 1) {
        PyErr_Format(PyExc_TypeError, "clear_code_bitmap() takes exactly 1 argument (%zd given)", nargs);
        return NULL;
    }
    table_delete((uintptr_t)args[0]);
    Py_RETURN_NONE;
}

static PyObject *py_clear_all_bitmaps(PyObject *self, PyObject *ignored) {
    (void)self;
    (void)ignored;
    table_clear_all(0);
    Py_RETURN_NONE;
}

static PyObject *py_lookup_action(PyObject *self, PyObject *const *args, Py_ssize_t nargs) {
    (void)self;
    if (nargs != 2) {
        PyErr_Format(PyExc_TypeError, "lookup_action() takes exactly 2 arguments (%zd given)", nargs);
        return NULL;
    }
    Py_ssize_t offset = PyLong_AsSsize_t(args[1]);
    if (offset == -1 && PyErr_Occurred()) {
        return NULL;
    }
    int action = table_lookup_action((uintptr_t)args[0], offset);
    return PyLong_FromLong((long)action);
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
    };
    PyObject *slots[8];
    if (resolve_kw_slots(args, nargs, kwnames, kw_names, 8, 7, slots, "record_mem_event") < 0) {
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

    uint64_t gen = 0;
    uint64_t seq = 0;
    for (;;) {
        cursor_lock();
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
    static const char *const kw_names[] = {"max_events"};
    PyObject *slots[1];
    if (resolve_kw_slots(args, nargs, kwnames, kw_names, 1, 0, slots, "drain_events") < 0) {
        return NULL;
    }

    Py_ssize_t max_events = 0;
    if (slots[0] != NULL) {
        max_events = PyLong_AsSsize_t(slots[0]);
        if (max_events == -1 && PyErr_Occurred()) {
            return NULL;
        }
    }

    drain_lock();
    cursor_lock();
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

    RewindMemEvent stack_buf[256];
    RewindMemEvent *events_buf = stack_buf;
    if (count > 256u) {
        events_buf = (RewindMemEvent *)malloc((size_t)count * sizeof(RewindMemEvent));
        if (events_buf == NULL) {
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
        events_buf[out_count++] = g_ring[idx];
        slot_unlock(idx);
    }

    if (consumed > 0u && !gen_aborted) {
        uint64_t target_r = r + consumed;
        cursor_lock();
        if (atomic_load_explicit(&g_ring_gen, memory_order_relaxed) == gen) {
            uint64_t cur_r = atomic_load_explicit(&g_ring_read_seq, memory_order_relaxed);
            if (cur_r < target_r) {
                atomic_store_explicit(&g_ring_read_seq, target_r, memory_order_relaxed);
            }
        }
        cursor_unlock();
    }
    drain_unlock();

    PyObject *list = PyList_New((Py_ssize_t)out_count);
    if (list == NULL) {
        if (events_buf != stack_buf) {
            free(events_buf);
        }
        return NULL;
    }
    for (size_t i = 0; i < out_count; ++i) {
        PyObject *tup = make_event_tuple(&events_buf[i]);
        if (tup == NULL) {
            Py_DECREF(list);
            if (events_buf != stack_buf) {
                free(events_buf);
            }
            return NULL;
        }
        PyList_SET_ITEM(list, (Py_ssize_t)i, tup);
    }
    if (events_buf != stack_buf) {
        free(events_buf);
    }
    return list;
}

static PyObject *py_peek_events(
    PyObject *self,
    PyObject *const *args,
    Py_ssize_t nargs,
    PyObject *kwnames
) {
    (void)self;
    static const char *const kw_names[] = {"limit"};
    PyObject *slots[1];
    if (resolve_kw_slots(args, nargs, kwnames, kw_names, 1, 0, slots, "peek_events") < 0) {
        return NULL;
    }

    Py_ssize_t limit = 256;
    if (slots[0] != NULL) {
        limit = PyLong_AsSsize_t(slots[0]);
        if (limit == -1 && PyErr_Occurred()) {
            return NULL;
        }
    }

    PyObject *list = PyList_New(0);
    if (list == NULL) {
        return NULL;
    }
    if (limit <= 0) {
        return list;
    }

    cursor_lock();
    uint64_t gen = atomic_load_explicit(&g_ring_gen, memory_order_relaxed);
    if ((gen & 1u) != 0u) {
        cursor_unlock();
        return list;
    }
    uint64_t w = atomic_load_explicit(&g_ring_write_seq, memory_order_relaxed);
    uint64_t r = atomic_load_explicit(&g_ring_read_seq, memory_order_relaxed);
    cursor_unlock();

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

static PyObject *py_clear_ring(PyObject *self, PyObject *ignored) {
    (void)self;
    (void)ignored;
    clear_lock();
    drain_lock();
    cursor_lock();
    uint64_t base_gen = atomic_load_explicit(&g_ring_gen, memory_order_relaxed);
    atomic_store_explicit(&g_ring_gen, base_gen + 1u, memory_order_release);
    atomic_store_explicit(&g_ring_write_seq, 0u, memory_order_relaxed);
    atomic_store_explicit(&g_ring_read_seq, 0u, memory_order_relaxed);
    cursor_unlock();

    for (size_t i = 0; i < REWIND_RING_CAPACITY; ++i) {
        slot_lock(i);
        atomic_store_explicit(&g_ring_slot_seq[i], 0u, memory_order_relaxed);
        slot_unlock(i);
    }

    cursor_lock();
    atomic_store_explicit(&g_ring_gen, base_gen + 2u, memory_order_release);
    cursor_unlock();
    drain_unlock();
    clear_unlock();
    Py_RETURN_NONE;
}

static PyObject *py_ring_stats(PyObject *self, PyObject *ignored) {
    (void)self;
    (void)ignored;
    cursor_lock();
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
        py_clear_ring,
        METH_NOARGS,
        "Reset the ring buffer cursors and slots.",
    },
    {
        "ring_stats",
        py_ring_stats,
        METH_NOARGS,
        "Return (write_seq, read_seq, capacity).",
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

static int rewindpy_native_exec(PyObject *m) {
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

#if PY_VERSION_HEX >= 0x030C0000
    if (g_code_watcher_id < 0) {
        g_code_watcher_id = PyCode_AddWatcher(rewind_code_watcher);
        if (g_code_watcher_id < 0) {
            return -1;
        }
    }
#endif

    table_lock();
    g_active_module_count++;
    table_unlock();

    return 0;
}

static void rewindpy_native_free(void *m) {
    (void)m;
    table_lock();
    if (g_active_module_count > 0) {
        --g_active_module_count;
    }
    int should_cleanup = (g_active_module_count == 0);
    table_unlock();
    if (!should_cleanup) {
        return;
    }
#if PY_VERSION_HEX >= 0x030C0000
    if (g_code_watcher_id >= 0 && Py_IsInitialized()) {
        PyCode_ClearWatcher(g_code_watcher_id);
        g_code_watcher_id = -1;
    }
#endif
    table_clear_all(1);
}

static PyModuleDef_Slot rewindpy_native_slots[] = {
    {Py_mod_exec, (void *)rewindpy_native_exec},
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
    .m_size = 0,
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
