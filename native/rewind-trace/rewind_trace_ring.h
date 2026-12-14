#ifndef REWIND_TRACE_RING_H
#define REWIND_TRACE_RING_H

#include <stddef.h>
#include <stdint.h>

#if !defined(__cplusplus)
#include <stdatomic.h>
#define REWIND_TRACE_ATOMIC(T) _Atomic T
#else
#define REWIND_TRACE_ATOMIC(T) T
#endif

/* Binary format constants (little-endian, 64-byte header + 64-byte fixed slots) */
#define REWIND_TRACE_MAGIC "RWTR0001"
#define REWIND_TRACE_MAGIC_LEN 8u
#define REWIND_TRACE_VERSION 1u
#define REWIND_TRACE_HEADER_SIZE 64u
#define REWIND_TRACE_SLOT_SIZE 64u
#define REWIND_TRACE_SLOT_PATH_CAP 48u
#define REWIND_TRACE_MIN_SLOTS 64u
#define REWIND_TRACE_DEFAULT_SLOTS 65536u
#define REWIND_TRACE_MAX_SLOTS 524288u
#define REWIND_TRACE_MAX_PATH_LEN 1024u

#define REWIND_TRACE_ENV_SHM "REWIND_TRACE_SHM"
#define REWIND_TRACE_ENV_FILE "REWIND_TRACE_FILE"
#define REWIND_TRACE_ENV_SLOTS "REWIND_TRACE_SLOTS"

/* Opcodes (uint8_t) */
#define REWIND_TRACE_OP_EMPTY 0u
#define REWIND_TRACE_OP_OPEN 1u
#define REWIND_TRACE_OP_OPEN_WRITE 2u
#define REWIND_TRACE_OP_FOPEN 3u
#define REWIND_TRACE_OP_STAT 4u
#define REWIND_TRACE_OP_EXEC 5u
#define REWIND_TRACE_OP_RENAME 6u
#define REWIND_TRACE_OP_CONT 7u
#define REWIND_TRACE_OP_OPEN_RDWR 8u

/* Header flags (uint32_t) */
#define REWIND_TRACE_HDR_FLAG_INCOMPLETE 0x01u
#define REWIND_TRACE_HDR_FLAG_SINK_ERROR 0x02u

/* Slot flags (uint8_t) */
#define REWIND_TRACE_FLAG_MORE 0x01u
#define REWIND_TRACE_FLAG_TRUNCATED 0x02u
#define REWIND_TRACE_FLAG_COMMITTED 0x04u
#define REWIND_TRACE_FLAG_IN_PROGRESS 0x08u

typedef struct RewindTraceRingHeader {
    uint8_t magic[8];                   /* offset 0:  "RWTR0001" */
    uint32_t version;                   /* offset 8:  1 */
    uint32_t slot_size;                 /* offset 12: 64 */
    uint32_t slot_count;                /* offset 16: power of 2 for SHM ring; 0 for linear append file */
    uint32_t flags;                     /* offset 20: reserved (0) */
    REWIND_TRACE_ATOMIC(uint64_t) head;    /* offset 24: monotonic next slot index */
    REWIND_TRACE_ATOMIC(uint64_t) dropped; /* offset 32: dropped event count */
    REWIND_TRACE_ATOMIC(uint64_t) written; /* offset 40: committed slot count */
    uint8_t reserved[16];               /* offset 48..64 */
} RewindTraceRingHeader;

typedef struct RewindTraceSlot {
    uint8_t opcode;                     /* offset 0 */
    REWIND_TRACE_ATOMIC(uint8_t) flags; /* offset 1: REWIND_TRACE_FLAG_* (COMMITTED stored with memory_order_release) */
    uint16_t path_len;                  /* offset 2: 0..=48 */
    uint32_t pid;                       /* offset 4: process id */
    uint64_t event_id;                  /* offset 8: base head index for multi-slot reassembly */
    uint8_t path[48];                   /* offset 16..64: UTF-8 path bytes, zero-padded */
} RewindTraceSlot;

#if !defined(__cplusplus)
_Static_assert(sizeof(RewindTraceRingHeader) == 64, "RewindTraceRingHeader must be 64 bytes");
_Static_assert(sizeof(RewindTraceSlot) == 64, "RewindTraceSlot must be 64 bytes");
_Static_assert((REWIND_TRACE_MIN_SLOTS & (REWIND_TRACE_MIN_SLOTS - 1u)) == 0u,
               "REWIND_TRACE_MIN_SLOTS must be a power of two");
_Static_assert((REWIND_TRACE_MAX_SLOTS & (REWIND_TRACE_MAX_SLOTS - 1u)) == 0u,
               "REWIND_TRACE_MAX_SLOTS must be a power of two");
_Static_assert(REWIND_TRACE_DEFAULT_SLOTS >= REWIND_TRACE_MIN_SLOTS &&
                   REWIND_TRACE_DEFAULT_SLOTS <= REWIND_TRACE_MAX_SLOTS,
               "REWIND_TRACE_DEFAULT_SLOTS must be within [MIN, MAX]");
_Static_assert((size_t)REWIND_TRACE_HEADER_SIZE +
                   (size_t)REWIND_TRACE_MAX_SLOTS * (size_t)REWIND_TRACE_SLOT_SIZE <=
                   (size_t)(64u * 1024u * 1024u),
               "Max SHM ring size must not exceed 64 MiB");
#endif

static inline size_t rewind_trace_ring_byte_size(uint32_t slot_count) {
    return sizeof(RewindTraceRingHeader) + (size_t)slot_count * sizeof(RewindTraceSlot);
}

#endif /* REWIND_TRACE_RING_H */
