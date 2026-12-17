use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use super::parser::{
    ClassView, CodeView, Instruction, MethodView, Operand, ACC_ABSTRACT, ACC_FINAL, ACC_PRIVATE,
    ACC_STATIC, ACC_SYNCHRONIZED, ACC_SYNTHETIC, ACC_VOLATILE,
};

/// Test-only javac-compiled fixture classes (seeded corpus + library false-positive shapes).
#[cfg(test)]
#[path = "corpus_fixtures.rs"]
mod corpus_fixtures;

// ---------------------------------------------------------------------------
// Public contract types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcurrencyBugKind {
    MissingVolatileSpinLoop,
    BrokenDoubleCheckedLocking,
    UnsynchronizedCheckThenAct,
    NonAtomicVolatileRmw,
    LockAcquisitionOrderCycle,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcurrencyFinding {
    pub kind: ConcurrencyBugKind,
    pub severity: String,
    pub class_name: String,
    pub method_name: String,
    pub descriptor: String,
    pub source_file: Option<String>,
    pub line: Option<u16>,
    pub bci: u32,
    pub field_or_lock: String,
    pub description: String,
    pub remediation: String,
    pub witness_chain: Vec<String>,
}

// ---------------------------------------------------------------------------
// Helpers & JVM opcode constants
// ---------------------------------------------------------------------------

#[inline]
fn s<T: AsRef<str> + ?Sized>(val: &T) -> &str {
    val.as_ref()
}

const OP_NOP: u8 = 0x00;
const OP_ACONST_NULL: u8 = 0x01;
const OP_SIPUSH: u8 = 0x11;
const OP_LDC: u8 = 0x12;
const OP_LDC_W: u8 = 0x13;
const OP_LDC2_W: u8 = 0x14;
const OP_ILOAD: u8 = 0x15;
const OP_LLOAD: u8 = 0x16;
const OP_FLOAD: u8 = 0x17;
const OP_DLOAD: u8 = 0x18;
const OP_ALOAD: u8 = 0x19;
const OP_ILOAD_0: u8 = 0x1A;
const OP_ILOAD_3: u8 = 0x1D;
const OP_LLOAD_0: u8 = 0x1E;
const OP_LLOAD_3: u8 = 0x21;
const OP_FLOAD_0: u8 = 0x22;
const OP_FLOAD_3: u8 = 0x25;
const OP_DLOAD_0: u8 = 0x26;
const OP_DLOAD_3: u8 = 0x29;
const OP_ALOAD_0: u8 = 0x2A;
const OP_ALOAD_3: u8 = 0x2D;
const OP_IALOAD: u8 = 0x2E;
const OP_LALOAD: u8 = 0x2F;
const OP_DALOAD: u8 = 0x31;
const OP_SALOAD: u8 = 0x35;
const OP_ISTORE: u8 = 0x36;
const OP_LSTORE: u8 = 0x37;
const OP_FSTORE: u8 = 0x38;
const OP_DSTORE: u8 = 0x39;
const OP_ASTORE: u8 = 0x3A;
const OP_ISTORE_0: u8 = 0x3B;
const OP_ISTORE_3: u8 = 0x3E;
const OP_LSTORE_0: u8 = 0x3F;
const OP_LSTORE_3: u8 = 0x42;
const OP_FSTORE_0: u8 = 0x43;
const OP_FSTORE_3: u8 = 0x46;
const OP_DSTORE_0: u8 = 0x47;
const OP_DSTORE_3: u8 = 0x4A;
const OP_ASTORE_0: u8 = 0x4B;
const OP_ASTORE_3: u8 = 0x4E;
const OP_IASTORE: u8 = 0x4F;
const OP_SASTORE: u8 = 0x56;
const OP_POP: u8 = 0x57;
const OP_POP2: u8 = 0x58;
const OP_DUP: u8 = 0x59;
const OP_DUP_X1: u8 = 0x5A;
const OP_DUP_X2: u8 = 0x5B;
const OP_DUP2: u8 = 0x5C;
const OP_DUP2_X1: u8 = 0x5D;
const OP_DUP2_X2: u8 = 0x5E;
const OP_SWAP: u8 = 0x5F;
const OP_IADD: u8 = 0x60;
const OP_INEG: u8 = 0x74;
const OP_LNEG: u8 = 0x75;
const OP_DNEG: u8 = 0x77;
const OP_LXOR: u8 = 0x83;
const OP_IINC: u8 = 0x84;
const OP_I2L: u8 = 0x85;
const OP_I2D: u8 = 0x87;
const OP_L2D: u8 = 0x8A;
const OP_F2L: u8 = 0x8C;
const OP_F2D: u8 = 0x8D;
const OP_D2L: u8 = 0x8F;
const OP_I2S: u8 = 0x93;
const OP_LCMP: u8 = 0x94;
const OP_DCMPG: u8 = 0x98;
const OP_IFEQ: u8 = 0x99;
const OP_IFNE: u8 = 0x9A;
const OP_IFLE: u8 = 0x9E;
const OP_IF_ICMPEQ: u8 = 0x9F;
const OP_IF_ACMPNE: u8 = 0xA6;
const OP_GOTO: u8 = 0xA7;
const OP_JSR: u8 = 0xA8;
const OP_RET: u8 = 0xA9;
const OP_TABLESWITCH: u8 = 0xAA;
const OP_LOOKUPSWITCH: u8 = 0xAB;
const OP_IRETURN: u8 = 0xAC;
const OP_RETURN: u8 = 0xB1;
const OP_GETSTATIC: u8 = 0xB2;
const OP_PUTSTATIC: u8 = 0xB3;
const OP_GETFIELD: u8 = 0xB4;
const OP_PUTFIELD: u8 = 0xB5;
const OP_INVOKEVIRTUAL: u8 = 0xB6;
const OP_INVOKESPECIAL: u8 = 0xB7;
const OP_INVOKESTATIC: u8 = 0xB8;
const OP_INVOKEINTERFACE: u8 = 0xB9;
const OP_INVOKEDYNAMIC: u8 = 0xBA;
const OP_NEW: u8 = 0xBB;
const OP_NEWARRAY: u8 = 0xBC;
const OP_ANEWARRAY: u8 = 0xBD;
const OP_ARRAYLENGTH: u8 = 0xBE;
const OP_ATHROW: u8 = 0xBF;
const OP_CHECKCAST: u8 = 0xC0;
const OP_INSTANCEOF: u8 = 0xC1;
const OP_MONITORENTER: u8 = 0xC2;
const OP_MONITOREXIT: u8 = 0xC3;
const OP_MULTIANEWARRAY: u8 = 0xC5;
const OP_IFNULL: u8 = 0xC6;
const OP_IFNONNULL: u8 = 0xC7;
const OP_GOTO_W: u8 = 0xC8;
const OP_JSR_W: u8 = 0xC9;

fn is_cond_branch(op: u8) -> bool {
    (OP_IFEQ..=OP_IF_ACMPNE).contains(&op) || op == OP_IFNULL || op == OP_IFNONNULL
}

fn is_uncond_branch(op: u8) -> bool {
    op == OP_GOTO || op == OP_GOTO_W
}

fn is_switch(op: u8) -> bool {
    op == OP_TABLESWITCH || op == OP_LOOKUPSWITCH
}

fn is_return_or_throw(op: u8) -> bool {
    (OP_IRETURN..=OP_RETURN).contains(&op) || op == OP_ATHROW || op == OP_RET
}

fn is_invoke(op: u8) -> bool {
    (OP_INVOKEVIRTUAL..=OP_INVOKEDYNAMIC).contains(&op)
}

fn is_array_load(op: u8) -> bool {
    (OP_IALOAD..=OP_SALOAD).contains(&op)
}

fn is_array_store(op: u8) -> bool {
    (OP_IASTORE..=OP_SASTORE).contains(&op)
}

fn is_arith_or_bit_op(op: u8) -> bool {
    (OP_IADD..=OP_LXOR).contains(&op)
}

fn desc_param_count(desc: &str) -> usize {
    let Some(inner) = desc.strip_prefix('(').and_then(|r| r.split(')').next()) else {
        return 0;
    };
    let bytes = inner.as_bytes();
    let mut i = 0;
    let mut count = 0;
    while i < bytes.len() {
        count += 1;
        while i < bytes.len() && bytes[i] == b'[' {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'L' {
            while i < bytes.len() && bytes[i] != b';' {
                i += 1;
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    count
}

fn parse_param_slot_types(desc: &str, is_static: bool) -> HashMap<u16, String> {
    let mut map = HashMap::new();
    let Some(inner) = desc.strip_prefix('(').and_then(|r| r.split(')').next()) else {
        return map;
    };
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    let mut slot: u16 = if is_static { 0 } else { 1 };
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && bytes[i] == b'[' {
            i += 1;
        }
        let is_array = i > start;
        let is_cat2 = if i < bytes.len() && bytes[i] == b'L' {
            while i < bytes.len() && bytes[i] != b';' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            let ty = if is_array {
                &inner[start..i]
            } else {
                inner[start..i]
                    .strip_prefix('L')
                    .and_then(|d| d.strip_suffix(';'))
                    .unwrap_or(&inner[start..i])
            };
            map.insert(slot, ty.to_string());
            false
        } else if i < bytes.len() {
            let ch = bytes[i];
            i += 1;
            let ty = &inner[start..i];
            map.insert(slot, ty.to_string());
            !is_array && (ch == b'J' || ch == b'D')
        } else {
            false
        };
        slot += if is_cat2 { 2 } else { 1 };
    }
    map
}

fn is_cat2_desc(desc: &str) -> bool {
    desc == "J" || desc == "D"
}

fn field_ref_target(cv: &ClassView<'_>, insn: &Instruction) -> Option<(String, String, String)> {
    match (insn.opcode, &insn.operand) {
        (OP_GETFIELD | OP_PUTFIELD | OP_GETSTATIC | OP_PUTSTATIC, Operand::CpIndex(idx)) => cv
            .cp
            .member_ref(*idx)
            .ok()
            .map(|mr| (mr.owner.into_owned(), mr.name.into_owned(), mr.descriptor.into_owned())),
        _ => None,
    }
}

fn invoke_target(cv: &ClassView<'_>, insn: &Instruction) -> Option<(String, String, String)> {
    match (insn.opcode, &insn.operand) {
        (OP_INVOKEVIRTUAL | OP_INVOKESPECIAL | OP_INVOKESTATIC, Operand::CpIndex(idx)) => cv
            .cp
            .member_ref(*idx)
            .ok()
            .map(|mr| (mr.owner.into_owned(), mr.name.into_owned(), mr.descriptor.into_owned())),
        (OP_INVOKEINTERFACE, Operand::InvokeInterface { cp_index, .. }) => cv
            .cp
            .member_ref(*cp_index)
            .ok()
            .map(|mr| (mr.owner.into_owned(), mr.name.into_owned(), mr.descriptor.into_owned())),
        (OP_INVOKEDYNAMIC, Operand::CpIndex(idx))
        | (OP_INVOKEDYNAMIC, Operand::InvokeDynamic { cp_index: idx }) => cv
            .resolve_invokedynamic_target(*idx)
            .map(|lt| (lt.impl_owner, lt.impl_name, lt.impl_descriptor)),
        _ => None,
    }
}

fn invoke_dynamic_descriptor(cv: &ClassView<'_>, insn: &Instruction) -> Option<String> {
    match (insn.opcode, &insn.operand) {
        (OP_INVOKEDYNAMIC, Operand::CpIndex(idx))
        | (OP_INVOKEDYNAMIC, Operand::InvokeDynamic { cp_index: idx }) => cv
            .cp
            .invoke_dynamic(*idx)
            .ok()
            .map(|indy| indy.descriptor.into_owned()),
        _ => None,
    }
}

fn branch_target_bci(insn: &Instruction) -> Option<u32> {
    if let Operand::Branch(offset) = insn.operand {
        let target = i64::from(insn.bci) + i64::from(offset);
        u32::try_from(target).ok()
    } else {
        None
    }
}

fn switch_targets_bci(insn: &Instruction) -> Vec<u32> {
    let mut out = Vec::new();
    match &insn.operand {
        Operand::TableSwitch {
            default_offset,
            offsets,
            ..
        } => {
            if let Ok(t) = u32::try_from(i64::from(insn.bci) + i64::from(*default_offset)) {
                out.push(t);
            }
            for &off in offsets {
                if let Ok(t) = u32::try_from(i64::from(insn.bci) + i64::from(off)) {
                    out.push(t);
                }
            }
        }
        Operand::LookupSwitch {
            default_offset,
            pairs,
        } => {
            if let Ok(t) = u32::try_from(i64::from(insn.bci) + i64::from(*default_offset)) {
                out.push(t);
            }
            for &(_, off) in pairs {
                if let Ok(t) = u32::try_from(i64::from(insn.bci) + i64::from(off)) {
                    out.push(t);
                }
            }
        }
        _ => {}
    }
    out
}

fn is_lock_owner(owner: &str) -> bool {
    owner.ends_with("/Lock")
        || owner.ends_with("ReentrantLock")
        || owner.ends_with("$ReadLock")
        || owner.ends_with("$WriteLock")
}

/// Memoized walk up the superclass / interface chain of program classes to a JDK lock type.
fn is_lock_subtype(
    class_map: &HashMap<String, &ClassView<'_>>,
    name: &str,
    memo: &mut HashMap<String, bool>,
    depth: usize,
) -> bool {
    if is_lock_owner(name) || name == "java/util/concurrent/locks/StampedLock" {
        return true;
    }
    if let Some(&known) = memo.get(name) {
        return known;
    }
    let Some(cv) = class_map.get(name) else {
        return false;
    };
    if depth > 64 {
        return false;
    }
    memo.insert(name.to_string(), false); // cycle guard
    let mut supers: Vec<String> = cv.interfaces.iter().map(|i| s(i).to_string()).collect();
    if let Some(sup) = cv.super_class.as_deref() {
        supers.push(sup.to_string());
    }
    let is_lock = supers
        .iter()
        .any(|sup| is_lock_subtype(class_map, sup, memo, depth + 1));
    memo.insert(name.to_string(), is_lock);
    is_lock
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SpinSyncKind {
    Barrier,
    PlainOrNonBarrier,
    Other,
}

fn classify_spin_sync_call(owner: &str, name: &str) -> SpinSyncKind {
    if (owner == "java/lang/Object" && matches!(name, "wait" | "notify" | "notifyAll"))
        || (owner == "java/util/concurrent/locks/LockSupport"
            && matches!(name, "park" | "parkNanos" | "parkUntil" | "unpark"))
    {
        return SpinSyncKind::Barrier;
    }
    if owner.starts_with("java/util/concurrent/atomic/") {
        if matches!(
            name,
            "get"
                | "set"
                | "getVolatile"
                | "setVolatile"
                | "getAcquire"
                | "setRelease"
                | "compareAndSet"
                | "compareAndExchange"
                | "compareAndExchangeAcquire"
                | "compareAndExchangeRelease"
                | "getAndSet"
                | "getAndIncrement"
                | "incrementAndGet"
                | "getAndDecrement"
                | "decrementAndGet"
                | "getAndAdd"
                | "addAndGet"
                | "getAndBitwiseOr"
                | "getAndBitwiseAnd"
                | "getAndBitwiseXor"
                | "getAndBitwiseOrAcquire"
                | "getAndBitwiseAndAcquire"
                | "getAndBitwiseXorAcquire"
                | "getAndBitwiseOrRelease"
                | "getAndBitwiseAndRelease"
                | "getAndBitwiseXorRelease"
                | "getAndUpdate"
                | "updateAndGet"
                | "getAndAccumulate"
                | "accumulateAndGet"
                | "attemptStamp"
                | "getStamp"
                | "getReference"
                | "isMarked"
                | "attemptMark"
                | "add"
                | "increment"
                | "decrement"
                | "sum"
                | "reset"
                | "sumThenReset"
                | "accumulate"
                | "getThenReset"
                | "intValue"
                | "longValue"
                | "floatValue"
                | "doubleValue"
                | "byteValue"
                | "shortValue"
        ) {
            return SpinSyncKind::Barrier;
        }
        return SpinSyncKind::PlainOrNonBarrier;
    }
    if owner == "java/lang/invoke/VarHandle" {
        if matches!(
            name,
            "getVolatile"
                | "setVolatile"
                | "getAcquire"
                | "setRelease"
                | "compareAndSet"
                | "compareAndExchange"
                | "compareAndExchangeAcquire"
                | "compareAndExchangeRelease"
        ) || name.starts_with("getAnd")
            || name.ends_with("Fence")
        {
            return SpinSyncKind::Barrier;
        }
        return SpinSyncKind::PlainOrNonBarrier;
    }
    if owner == "sun/misc/Unsafe" || owner == "jdk/internal/misc/Unsafe" {
        if name.ends_with("Volatile")
            || name.ends_with("Release")
            || name.ends_with("Acquire")
            || name.ends_with("Fence")
            || matches!(
                name,
                "park" | "unpark" | "monitorEnter" | "monitorExit" | "tryMonitorEnter"
            )
            || (name.starts_with("compareAnd")
                && !name.ends_with("Plain")
                && !name.ends_with("Opaque"))
            || (name.starts_with("getAnd")
                && !name.ends_with("Plain")
                && !name.ends_with("Opaque"))
        {
            return SpinSyncKind::Barrier;
        }
        return SpinSyncKind::PlainOrNonBarrier;
    }
    SpinSyncKind::Other
}

fn is_collection_cta_read(owner: &str, name: &str) -> bool {
    (owner.ends_with("Map")
        || owner.ends_with("Set")
        || owner.ends_with("List")
        || owner.ends_with("Queue")
        || owner.ends_with("Collection"))
        && matches!(name, "containsKey" | "get" | "isEmpty" | "contains")
}

fn is_collection_cta_write(owner: &str, name: &str, desc: &str) -> bool {
    if owner.ends_with("Map") {
        return match name {
            "put" => true,
            // 3-arg `replace(K, oldV, newV)` is conditional atomic CAS; 2-arg `replace(K, newV)` is not.
            "replace" => desc_param_count(desc) != 3,
            // 2-arg `remove(K, expectedV)` is conditional atomic CAS; 1-arg `remove(K)` is not.
            "remove" => desc_param_count(desc) != 2,
            _ => false,
        };
    }
    (owner.ends_with("Set")
        || owner.ends_with("List")
        || owner.ends_with("Queue")
        || owner.ends_with("Collection"))
        && matches!(name, "put" | "remove" | "add" | "set" | "offer" | "poll")
}

/// `java.util.concurrent` collection types (internal name): their users expect concurrent access.
fn is_concurrent_collection_type(ty: &str) -> bool {
    let Some(simple) = ty.strip_prefix("java/util/concurrent/") else {
        return false;
    };
    !simple.contains('/')
        && (simple.starts_with("Concurrent")
            || simple.starts_with("CopyOnWrite")
            || simple.ends_with("BlockingQueue")
            || simple.ends_with("BlockingDeque")
            || simple == "LinkedTransferQueue"
            || simple == "TransferQueue")
}

/// Classification of atomic guard operations: success-returning CAS / `tryLock` vs.
/// old-value-returning `getAndSet` operations whose winner depends on the returned previous value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AtomicGuardOp {
    SuccessBool,
    PreviousValue,
}

fn classify_atomic_guard_op(
    prog: &ProgramIndex<'_>,
    owner: &str,
    name: &str,
    desc: &str,
) -> Option<AtomicGuardOp> {
    if (owner.starts_with("java/util/concurrent/atomic/")
        && matches!(
            name,
            "compareAndSet"
                | "weakCompareAndSet"
                | "weakCompareAndSetVolatile"
                | "weakCompareAndSetAcquire"
                | "weakCompareAndSetRelease"
                | "weakCompareAndSetPlain"
        )
        && desc.ends_with(")Z"))
        || (owner == "java/lang/invoke/VarHandle"
            && name == "compareAndSet"
            && desc.ends_with(")Z"))
        || (name == "tryLock" && desc == "()Z" && prog.is_lock_type(owner))
    {
        return Some(AtomicGuardOp::SuccessBool);
    }
    if (owner.starts_with("java/util/concurrent/atomic/") && name == "getAndSet")
        || (owner == "java/lang/invoke/VarHandle" && name == "getAndSet")
    {
        return Some(AtomicGuardOp::PreviousValue);
    }
    None
}

// ---------------------------------------------------------------------------
// Program index
// ---------------------------------------------------------------------------

fn canonical_nest_host<'a>(cv: &'a ClassView<'_>) -> &'a str {
    cv.nest_host.as_deref().unwrap_or_else(|| {
        let cls = s(&cv.this_class);
        cls.split('$').next().unwrap_or(cls)
    })
}

/// Trace the value operand of a `PUTFIELD`/`PUTSTATIC` inside `<init>`/`<clinit>` backwards
/// through `OP_CHECKCAST`, `OP_DUP`, and `ASTORE`/`ALOAD` local spills (Kotlin/javac patterns)
/// to recover candidate runtime types.
fn trace_init_value_types(cv: &ClassView<'_>, insns: &[Instruction], put_idx: usize) -> Vec<String> {
    let mut types = Vec::new();
    let Some(mut cur) = put_idx.checked_sub(1) else {
        return types;
    };
    let mut steps = 0usize;
    while steps < 16 {
        steps += 1;
        let op = insns[cur].opcode;
        if is_invoke(op) {
            if op == OP_INVOKEDYNAMIC {
                if let Some(c_desc) = invoke_dynamic_descriptor(cv, &insns[cur]) {
                    let ret = c_desc.rsplit(')').next().unwrap_or("V");
                    let ty = ret.trim_start_matches('L').trim_end_matches(';').to_string();
                    if !ty.is_empty() && ty != "V" {
                        types.push(ty);
                    }
                }
            } else if let Some((c_owner, c_name, c_desc)) = invoke_target(cv, &insns[cur]) {
                let ty = if c_name == "<init>" {
                    c_owner
                } else {
                    let ret = c_desc.rsplit(')').next().unwrap_or("V");
                    ret.trim_start_matches('L').trim_end_matches(';').to_string()
                };
                if !ty.is_empty() && ty != "V" {
                    types.push(ty);
                }
            }
            break;
        } else if op == OP_CHECKCAST {
            if let Operand::CpIndex(cp_idx) = insns[cur].operand {
                if let Ok(cast_ty) = cv.cp.class_name(cp_idx) {
                    types.push(cast_ty.into_owned());
                }
            }
            let Some(prev) = cur.checked_sub(1) else {
                break;
            };
            cur = prev;
        } else if op == OP_DUP {
            let Some(prev) = cur.checked_sub(1) else {
                break;
            };
            cur = prev;
        } else if let Some((slot, false)) = local_load_slot(&insns[cur]) {
            let mut found_store = None;
            for j in (0..cur).rev() {
                if local_store_slot(&insns[j]) == Some(slot) {
                    found_store = Some(j);
                    break;
                }
            }
            let Some(store_idx) = found_store.and_then(|j| j.checked_sub(1)) else {
                break;
            };
            cur = store_idx;
        } else if local_store_slot(&insns[cur]).is_some()
            && cur > 0
            && insns[cur - 1].opcode == OP_DUP
        {
            // Pattern: `<producer>; dup; astore_k; putfield` leaves the dup'd value on stack.
            let Some(prev) = cur.checked_sub(2) else {
                break;
            };
            cur = prev;
        } else {
            break;
        }
    }
    types
}

struct ProgramIndex<'a> {
    class_map: HashMap<String, &'a ClassView<'a>>,
    nest_host_by_class: HashMap<String, String>,
    subclasses: HashMap<String, Vec<String>>,
    field_flags: HashMap<(String, String, String), u16>,
    fields_written_outside_init: HashSet<(String, String, String)>,
    /// Types a field is initialized with in its declaring class's `<init>`/`<clinit>`
    /// (`new T(..)` -> `T`, `factory(..)` -> the factory's declared return type).
    field_init_types: HashMap<(String, String, String), Vec<String>>,
    /// Fields annotated `@GuardedBy` (any package).
    guarded_by_fields: HashSet<(String, String, String)>,
    /// Program classes that are `java.util.concurrent.locks.Lock`s through their superclass /
    /// interface chain (e.g. Guava `LocalCache$Segment extends ReentrantLock`).
    lock_types: HashSet<String>,
}

impl<'a> ProgramIndex<'a> {
    fn build(classes: &'a [ClassView<'a>]) -> Self {
        let mut class_map = HashMap::new();
        let mut nest_host_by_class = HashMap::new();
        let mut subclasses: HashMap<String, Vec<String>> = HashMap::new();
        let mut field_flags = HashMap::new();
        let mut guarded_by_fields = HashSet::new();

        for cv in classes {
            let cls = s(&cv.this_class).to_string();
            nest_host_by_class.insert(cls.clone(), canonical_nest_host(cv).to_string());
            class_map.insert(cls.clone(), cv);
            if let Some(sup) = cv.super_class.as_deref() {
                subclasses.entry(sup.to_string()).or_default().push(cls.clone());
            }
            for iface in &cv.interfaces {
                subclasses
                    .entry(s(iface).to_string())
                    .or_default()
                    .push(cls.clone());
            }
            for f in &cv.fields {
                let fdesc = s(&f.descriptor).to_string();
                let key = (cls.clone(), s(&f.name).to_string(), fdesc);
                field_flags.insert(key.clone(), f.access_flags);
                if f.annotations.iter().any(|a| a.descriptor.ends_with("GuardedBy;")) {
                    guarded_by_fields.insert(key);
                }
            }
        }

        let mut fields_written_outside_init = HashSet::new();
        let mut field_init_types: HashMap<(String, String, String), Vec<String>> = HashMap::new();
        for cv in classes {
            let cls = s(&cv.this_class);
            for m in &cv.methods {
                let mname = s(&m.name);
                let is_init = mname == "<init>" || mname == "<clinit>";
                let Some(code) = m.code.as_ref() else {
                    continue;
                };
                let Ok(insns) = code.decode_instructions() else {
                    continue;
                };
                for (idx, insn) in insns.iter().enumerate() {
                    if insn.opcode != OP_PUTFIELD && insn.opcode != OP_PUTSTATIC {
                        continue;
                    }
                    let Some((owner, name, desc)) = field_ref_target(cv, insn) else {
                        continue;
                    };
                    if !is_init {
                        fields_written_outside_init.insert((owner, name, desc));
                        continue;
                    }
                    if owner != cls {
                        continue;
                    }
                    let tys = trace_init_value_types(cv, &insns, idx);
                    if !tys.is_empty() {
                        field_init_types
                            .entry((owner, name, desc))
                            .or_default()
                            .extend(tys);
                    }
                }
            }
        }

        let mut lock_memo: HashMap<String, bool> = HashMap::new();
        let names: Vec<String> = class_map.keys().cloned().collect();
        for name in &names {
            is_lock_subtype(&class_map, name, &mut lock_memo, 0);
        }
        let lock_types = lock_memo
            .into_iter()
            .filter(|(name, is_lock)| *is_lock && class_map.contains_key(name))
            .map(|(name, _)| name)
            .collect();

        Self {
            class_map,
            nest_host_by_class,
            subclasses,
            field_flags,
            fields_written_outside_init,
            field_init_types,
            guarded_by_fields,
            lock_types,
        }
    }

    #[allow(dead_code)]
    fn nest_host<'s>(&'s self, cls: &'s str) -> &'s str {
        self.nest_host_by_class
            .get(cls)
            .map(String::as_str)
            .unwrap_or_else(|| cls.split('$').next().unwrap_or(cls))
    }

    fn is_lock_type(&self, owner: &str) -> bool {
        is_lock_owner(owner) || self.lock_types.contains(owner)
    }

    fn is_stamped_lock_type(&self, owner: &str) -> bool {
        let mut cur = Some(owner);
        let mut seen = HashSet::new();
        while let Some(c) = cur {
            if c == "java/util/concurrent/locks/StampedLock" {
                return true;
            }
            if !seen.insert(c) {
                break;
            }
            cur = self
                .class_map
                .get(c)
                .and_then(|cv| cv.super_class.as_deref());
        }
        false
    }

    /// `lock`/`lockInterruptibly`/`tryLock` on a `Lock` (including program subclasses that
    /// inherit them, invoked through the subclass as owner), plus `StampedLock` acquire methods.
    fn is_lock_acquire(&self, owner: &str, name: &str) -> bool {
        if self.is_stamped_lock_type(owner) {
            return matches!(
                name,
                "readLock"
                    | "writeLock"
                    | "readLockInterruptibly"
                    | "writeLockInterruptibly"
                    | "tryReadLock"
                    | "tryWriteLock"
                    | "tryConvertToReadLock"
                    | "tryConvertToWriteLock"
            );
        }
        matches!(name, "lock" | "lockInterruptibly" | "tryLock") && self.is_lock_type(owner)
    }

    fn is_conditional_lock_acquire(&self, owner: &str, name: &str, desc: &str) -> bool {
        if self.is_stamped_lock_type(owner) {
            return matches!(
                name,
                "tryReadLock"
                    | "tryWriteLock"
                    | "tryConvertToReadLock"
                    | "tryConvertToWriteLock"
            );
        }
        name == "tryLock"
            && matches!(desc, "()Z" | "(JLjava/util/concurrent/TimeUnit;)Z")
            && self.is_lock_type(owner)
    }

    fn is_lock_release(&self, owner: &str, name: &str) -> bool {
        if self.is_stamped_lock_type(owner) {
            return matches!(name, "unlock" | "unlockRead" | "unlockWrite");
        }
        name == "unlock" && self.is_lock_type(owner)
    }

    /// True when the field's declared type, or a type it is initialized with in its declaring
    /// class's constructor / static initializer, is a `java.util.concurrent` collection: the
    /// author expects concurrent access, so a non-atomic compound operation on it is a bug.
    fn is_concurrent_collection_field(&self, owner: &str, name: &str, desc: &str) -> bool {
        let Some((decl, _)) = self.resolve_field_flags(owner, name, desc) else {
            return false;
        };
        is_concurrent_collection_type(desc.trim_start_matches('L').trim_end_matches(';'))
            || self
                .field_init_types
                .get(&(decl, name.to_string(), desc.to_string()))
                .is_some_and(|tys| tys.iter().any(|t| is_concurrent_collection_type(t)))
    }

    /// Primitive, boolean or (program) enum descriptor: a state flag rather than a reference.
    fn is_state_flag_type(&self, desc: &str) -> bool {
        if desc.len() == 1 {
            return true;
        }
        desc.strip_prefix('L')
            .and_then(|d| d.strip_suffix(';'))
            .and_then(|d| self.class_map.get(d))
            .is_some_and(|cv| cv.super_class.as_deref() == Some("java/lang/Enum"))
    }

    /// Resolves `(owner, name, descriptor)` across `owner`, its superinterfaces (recursive DFS),
    /// and its superclasses per JVMS §5.4.3.2, matching exact descriptor so shadowed/overloaded
    /// bytecode fields with distinct descriptors never collide.
    fn resolve_field_flags(&self, owner: &str, name: &str, desc: &str) -> Option<(String, u16)> {
        fn resolve_in_interfaces<'a>(
            prog: &'a ProgramIndex<'_>,
            roots: &[impl AsRef<str>],
            name: &str,
            desc: &str,
            visited: &mut HashSet<String>,
        ) -> Option<(String, u16)> {
            let mut stack: Vec<String> = roots.iter().rev().map(|i| s(i).to_string()).collect();
            while let Some(iface) = stack.pop() {
                if !visited.insert(iface.clone()) {
                    continue;
                }
                if let Some(&flags) =
                    prog.field_flags
                        .get(&(iface.clone(), name.to_string(), desc.to_string()))
                {
                    return Some((iface, flags));
                }
                if let Some(icv) = prog.class_map.get(&iface) {
                    for sup_iface in icv.interfaces.iter().rev() {
                        let sup_name = s(sup_iface);
                        if !visited.contains(sup_name) {
                            stack.push(sup_name.to_string());
                        }
                    }
                }
            }
            None
        }

        let mut cur = owner.to_string();
        let mut seen = HashSet::new();
        while seen.insert(cur.clone()) {
            if let Some(&flags) =
                self.field_flags
                    .get(&(cur.clone(), name.to_string(), desc.to_string()))
            {
                return Some((cur, flags));
            }
            if let Some(cv) = self.class_map.get(&cur) {
                if let Some(found) =
                    resolve_in_interfaces(self, &cv.interfaces, name, desc, &mut seen)
                {
                    return Some(found);
                }
                if let Some(sup) = cv.super_class.as_deref() {
                    cur = sup.to_string();
                    continue;
                }
            }
            break;
        }
        None
    }

    fn is_field_written_outside_init(&self, owner: &str, name: &str, desc: &str) -> bool {
        if self.fields_written_outside_init.contains(&(
            owner.to_string(),
            name.to_string(),
            desc.to_string(),
        )) {
            return true;
        }
        if let Some((decl_owner, _)) = self.resolve_field_flags(owner, name, desc) {
            return self.fields_written_outside_init.contains(&(
                decl_owner,
                name.to_string(),
                desc.to_string(),
            ));
        }
        false
    }
}

// ---------------------------------------------------------------------------
// CFG + abstract stack/local & lock-depth analyzer
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
enum LockId {
    This(String),
    ClassLock(String),
    Field(String, String, String),
    Param(String, u16),
    Opaque(u32),
}

impl LockId {
    fn display_label(&self) -> String {
        match self {
            LockId::This(c) => format!("this({})", c.replace('/', ".")),
            LockId::ClassLock(c) => format!("{}.class", c.replace('/', ".")),
            LockId::Field(o, n, _) => format!("{}.{}", o.replace('/', "."), n),
            LockId::Param(ty, slot) => format!("param#{}({})", slot, ty.replace('/', ".")),
            LockId::Opaque(bci) => format!("monitor@{bci}"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ValOrigin {
    This(String),
    Param(String, u16),
    Field(String, String, String),
    ClassObj(String),
    CollectionCheck(String, String, String, String),
    ArithOfField(String, String, String),
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum TryLockOrigin {
    Bool {
        lock: LockId,
        call_bci: u32,
    },
    Stamp {
        lock: LockId,
        call_bci: u32,
    },
    StampCmp {
        lock: LockId,
        call_bci: u32,
        zero_on_right: bool,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AbsVal {
    producers: BTreeSet<u32>,
    origin: ValOrigin,
    is_cat2: bool,
    const_int: Option<i64>,
    const_null: Option<bool>,
    try_lock: Option<TryLockOrigin>,
}

impl AbsVal {
    fn new(bci: u32, origin: ValOrigin, is_cat2: bool) -> Self {
        let mut producers = BTreeSet::new();
        producers.insert(bci);
        let const_null = match &origin {
            ValOrigin::This(_) | ValOrigin::ClassObj(_) => Some(false),
            _ => None,
        };
        Self {
            producers,
            origin,
            is_cat2,
            const_int: None,
            const_null,
            try_lock: None,
        }
    }

    fn const_int(bci: u32, value: i64, is_cat2: bool) -> Self {
        let mut producers = BTreeSet::new();
        producers.insert(bci);
        Self {
            producers,
            origin: ValOrigin::Other,
            is_cat2,
            const_int: Some(value),
            const_null: None,
            try_lock: None,
        }
    }

    fn with_const_null(mut self, is_null: bool) -> Self {
        self.const_null = Some(is_null);
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum BranchLockAction {
    Acquire { lock: LockId, call_bci: u32 },
    Fail { lock: LockId, call_bci: u32 },
    None,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct BlockState {
    stack: Vec<AbsVal>,
    locals: BTreeMap<u16, AbsVal>,
    held_locks: Vec<LockId>,
    /// Must-held locks paired with guaranteed hold multiplicity (`>= 1`).
    must_held_locks: Vec<(LockId, u16)>,
    /// May-held locks paired with reentrant hold multiplicity (`>= 1`).
    may_held_locks: Vec<(LockId, u16)>,
    /// Conditional lock acquisitions not yet resolved by a success/fail branch check:
    /// maps `lock -> (call_bci, was_already_may_held)`.
    speculative_try_locks: BTreeMap<LockId, (u32, bool)>,
}

const MAX_MAY_HELD_LOCKS: usize = 16;
const MAX_MAY_LOCK_MULTIPLICITY: u16 = 16;

fn push_may_lock(may_held: &mut Vec<(LockId, u16)>, lock: &LockId) {
    if let Some((_, count)) = may_held.iter_mut().find(|(l, _)| l == lock) {
        *count = (*count).saturating_add(1).min(MAX_MAY_LOCK_MULTIPLICITY);
    } else if may_held.len() < MAX_MAY_HELD_LOCKS {
        may_held.push((lock.clone(), 1));
    }
}

fn pop_may_lock(may_held: &mut Vec<(LockId, u16)>, lock: &LockId) {
    if let Some(pos) = may_held.iter().rposition(|(l, _)| l == lock) {
        if may_held[pos].1 > 1 {
            may_held[pos].1 -= 1;
        } else {
            may_held.remove(pos);
        }
    }
}

fn push_must_lock(must_held: &mut Vec<(LockId, u16)>, lock: &LockId) {
    if let Some((_, count)) = must_held.iter_mut().find(|(l, _)| l == lock) {
        *count = (*count).saturating_add(1);
    } else if must_held.len() < MAX_MAY_HELD_LOCKS {
        must_held.push((lock.clone(), 1));
    }
}

fn pop_must_lock(must_held: &mut Vec<(LockId, u16)>, lock: &LockId) -> bool {
    if let Some(pos) = must_held.iter().rposition(|(l, _)| l == lock) {
        if must_held[pos].1 > 1 {
            must_held[pos].1 -= 1;
        } else {
            must_held.remove(pos);
        }
        true
    } else {
        false
    }
}

fn may_held_contains(may_held: &[(LockId, u16)], lock: &LockId) -> bool {
    may_held.iter().any(|(l, c)| l == lock && *c > 0)
}

fn may_held_ids(may_held: &[(LockId, u16)]) -> Vec<LockId> {
    may_held.iter().map(|(l, _)| l.clone()).collect()
}

fn must_held_ids(must_held: &[(LockId, u16)]) -> Vec<LockId> {
    must_held.iter().map(|(l, _)| l.clone()).collect()
}

fn eval_single_try_lock_branch(op: u8, v: &AbsVal) -> (BranchLockAction, BranchLockAction) {
    let Some(tlo) = v.try_lock.as_ref() else {
        return (BranchLockAction::None, BranchLockAction::None);
    };
    match tlo {
        TryLockOrigin::Bool { lock, call_bci } => {
            let acq = BranchLockAction::Acquire {
                lock: lock.clone(),
                call_bci: *call_bci,
            };
            let fail = BranchLockAction::Fail {
                lock: lock.clone(),
                call_bci: *call_bci,
            };
            match op {
                OP_IFEQ => (fail, acq),
                OP_IFNE => (acq, fail),
                _ => (BranchLockAction::None, BranchLockAction::None),
            }
        }
        TryLockOrigin::StampCmp {
            lock,
            call_bci,
            zero_on_right,
        } => {
            let acq = BranchLockAction::Acquire {
                lock: lock.clone(),
                call_bci: *call_bci,
            };
            let fail = BranchLockAction::Fail {
                lock: lock.clone(),
                call_bci: *call_bci,
            };
            match op {
                OP_IFEQ => (fail, acq),
                OP_IFNE => (acq, fail),
                0x9D if *zero_on_right => (acq, fail), // IFGT (stamp > 0)
                OP_IFLE if *zero_on_right => (fail, acq), // IFLE (stamp <= 0)
                0x9B if !*zero_on_right => (acq, fail), // IFLT (0 < stamp)
                0x9C if !*zero_on_right => (fail, acq), // IFGE (0 >= stamp)
                _ => (BranchLockAction::None, BranchLockAction::None),
            }
        }
        TryLockOrigin::Stamp { .. } => (BranchLockAction::None, BranchLockAction::None),
    }
}

fn eval_icmp_try_lock_branch(op: u8, v1: &AbsVal, v2: &AbsVal) -> (BranchLockAction, BranchLockAction) {
    let pair = match (v1.try_lock.as_ref(), v2.const_int, v2.try_lock.as_ref(), v1.const_int) {
        (Some(tlo), Some(c), _, _) => Some((tlo, c)),
        (_, _, Some(tlo), Some(c)) => Some((tlo, c)),
        _ => None,
    };
    let Some((tlo, c)) = pair else {
        return (BranchLockAction::None, BranchLockAction::None);
    };
    match (tlo, c) {
        (TryLockOrigin::Bool { lock, call_bci }, 0) => {
            let acq = BranchLockAction::Acquire {
                lock: lock.clone(),
                call_bci: *call_bci,
            };
            let fail = BranchLockAction::Fail {
                lock: lock.clone(),
                call_bci: *call_bci,
            };
            match op {
                OP_IF_ICMPEQ => (fail, acq),
                0xA0 => (acq, fail), // IF_ICMPNE
                _ => (BranchLockAction::None, BranchLockAction::None),
            }
        }
        (TryLockOrigin::Bool { lock, call_bci }, 1) => {
            let acq = BranchLockAction::Acquire {
                lock: lock.clone(),
                call_bci: *call_bci,
            };
            let fail = BranchLockAction::Fail {
                lock: lock.clone(),
                call_bci: *call_bci,
            };
            match op {
                OP_IF_ICMPEQ => (acq, fail),
                0xA0 => (fail, acq), // IF_ICMPNE
                _ => (BranchLockAction::None, BranchLockAction::None),
            }
        }
        (TryLockOrigin::StampCmp { lock, call_bci, .. }, 0) => {
            let acq = BranchLockAction::Acquire {
                lock: lock.clone(),
                call_bci: *call_bci,
            };
            let fail = BranchLockAction::Fail {
                lock: lock.clone(),
                call_bci: *call_bci,
            };
            match op {
                OP_IF_ICMPEQ => (fail, acq),
                0xA0 => (acq, fail), // IF_ICMPNE
                _ => (BranchLockAction::None, BranchLockAction::None),
            }
        }
        _ => (BranchLockAction::None, BranchLockAction::None),
    }
}

fn apply_branch_lock_action(st: &mut BlockState, action: &BranchLockAction) {
    match action {
        BranchLockAction::Acquire { lock, call_bci } => {
            if let Some(&(_, was_may_held)) = st
                .speculative_try_locks
                .get(lock)
                .filter(|&&(cb, _)| cb == *call_bci)
            {
                st.speculative_try_locks.remove(lock);
                st.held_locks.push(lock.clone());
                push_must_lock(&mut st.must_held_locks, lock);
                if was_may_held {
                    push_may_lock(&mut st.may_held_locks, lock);
                }
            }
        }
        BranchLockAction::Fail { lock, call_bci } => {
            if st
                .speculative_try_locks
                .get(lock)
                .is_some_and(|&(cb, _)| cb == *call_bci)
            {
                let (_, was_may_held) = st.speculative_try_locks.remove(lock).unwrap();
                if !was_may_held {
                    pop_may_lock(&mut st.may_held_locks, lock);
                }
            }
        }
        BranchLockAction::None => {}
    }
}

fn is_non_blocking_try_lock(owner: &str, name: &str, desc: &str) -> bool {
    (name == "tryLock" && desc == "()Z")
        || (owner == "java/util/concurrent/locks/StampedLock"
            && matches!(
                name,
                "tryReadLock" | "tryWriteLock" | "tryConvertToReadLock" | "tryConvertToWriteLock"
            )
            && matches!(desc, "()J" | "(J)J"))
}

impl BlockState {
    fn merge_from(&mut self, other: &Self) -> bool {
        let mut changed = false;

        let min_len = self.stack.len().min(other.stack.len());
        if self.stack.len() > min_len {
            let drop_prefix = self.stack.len() - min_len;
            self.stack.drain(..drop_prefix);
            changed = true;
        }
        for i in 0..min_len {
            let s_idx = self.stack.len() - 1 - i;
            let o_idx = other.stack.len() - 1 - i;
            for &p in &other.stack[o_idx].producers {
                if self.stack[s_idx].producers.insert(p) {
                    changed = true;
                }
            }
            if self.stack[s_idx].origin != other.stack[o_idx].origin
                && self.stack[s_idx].origin != ValOrigin::Other
            {
                self.stack[s_idx].origin = ValOrigin::Other;
                changed = true;
            }
            if self.stack[s_idx].const_int != other.stack[o_idx].const_int
                && self.stack[s_idx].const_int.is_some()
            {
                self.stack[s_idx].const_int = None;
                changed = true;
            }
            if self.stack[s_idx].const_null != other.stack[o_idx].const_null
                && self.stack[s_idx].const_null.is_some()
            {
                self.stack[s_idx].const_null = None;
                changed = true;
            }
            if self.stack[s_idx].try_lock != other.stack[o_idx].try_lock
                && self.stack[s_idx].try_lock.is_some()
            {
                self.stack[s_idx].try_lock = None;
                changed = true;
            }
        }

        for (&slot, oval) in &other.locals {
            match self.locals.get_mut(&slot) {
                None => {
                    self.locals.insert(slot, oval.clone());
                    changed = true;
                }
                Some(sval) => {
                    for &p in &oval.producers {
                        if sval.producers.insert(p) {
                            changed = true;
                        }
                    }
                    if sval.origin != oval.origin && sval.origin != ValOrigin::Other {
                        sval.origin = ValOrigin::Other;
                        changed = true;
                    }
                    if sval.const_int != oval.const_int && sval.const_int.is_some() {
                        sval.const_int = None;
                        changed = true;
                    }
                    if sval.const_null != oval.const_null && sval.const_null.is_some() {
                        sval.const_null = None;
                        changed = true;
                    }
                    if sval.try_lock != oval.try_lock && sval.try_lock.is_some() {
                        sval.try_lock = None;
                        changed = true;
                    }
                }
            }
        }

        // Conservative must-lock merge: keep common prefix so any unlocked path keeps depth 0.
        let common_len = self
            .held_locks
            .iter()
            .zip(other.held_locks.iter())
            .take_while(|(a, b)| a == b)
            .count();
        if common_len < self.held_locks.len() {
            self.held_locks.truncate(common_len);
            changed = true;
        }

        // Must-lock merge: intersection across incoming paths, taking min hold count so
        // only locks definitely held on every incoming path remain in `must_held_locks`.
        let mut idx = 0;
        while idx < self.must_held_locks.len() {
            let lock = &self.must_held_locks[idx].0;
            if let Some((_, other_count)) = other.must_held_locks.iter().find(|(l, _)| l == lock)
            {
                if *other_count < self.must_held_locks[idx].1 {
                    self.must_held_locks[idx].1 = *other_count;
                    changed = true;
                }
                idx += 1;
            } else {
                self.must_held_locks.remove(idx);
                changed = true;
            }
        }

        // May-lock merge: union across incoming paths (capped), taking max hold count so
        // reentrant acquisitions along any incoming path remain protected on partial unlock.
        for (lock, other_count) in &other.may_held_locks {
            if let Some((_, self_count)) = self.may_held_locks.iter_mut().find(|(l, _)| l == lock)
            {
                if *other_count > *self_count {
                    *self_count = *other_count;
                    changed = true;
                }
            } else if self.may_held_locks.len() < MAX_MAY_HELD_LOCKS {
                self.may_held_locks.push((lock.clone(), *other_count));
                changed = true;
            }
        }

        let before_spec = self.speculative_try_locks.len();
        self.speculative_try_locks
            .retain(|k, v| other.speculative_try_locks.get(k) == Some(v));
        if self.speculative_try_locks.len() != before_spec {
            changed = true;
        }

        changed
    }
}

#[derive(Clone, Debug)]
struct BasicBlock {
    start_idx: usize,
    end_idx: usize,
    succs: Vec<usize>,
    exc_succs: Vec<usize>,
}

fn build_cfg(
    insns: &[Instruction],
    bci_to_idx: &HashMap<u32, usize>,
    exception_table: &[super::parser::ExceptionHandler],
) -> (Vec<BasicBlock>, Vec<usize>) {
    let n = insns.len();
    if n == 0 {
        return (Vec::new(), Vec::new());
    }
    let mut is_leader = vec![false; n];
    is_leader[0] = true;
    for ex in exception_table {
        if let Some(&h_idx) = bci_to_idx.get(&u32::from(ex.handler_pc)) {
            is_leader[h_idx] = true;
        }
    }
    for (idx, insn) in insns.iter().enumerate() {
        let op = insn.opcode;
        if is_cond_branch(op) || is_uncond_branch(op) || op == OP_JSR || op == OP_JSR_W {
            if let Some(target) = branch_target_bci(insn) {
                if let Some(&t_idx) = bci_to_idx.get(&target) {
                    is_leader[t_idx] = true;
                }
            }
            if idx + 1 < n {
                is_leader[idx + 1] = true;
            }
        } else if is_switch(op) {
            for target in switch_targets_bci(insn) {
                if let Some(&t_idx) = bci_to_idx.get(&target) {
                    is_leader[t_idx] = true;
                }
            }
            if idx + 1 < n {
                is_leader[idx + 1] = true;
            }
        } else if is_return_or_throw(op) && idx + 1 < n {
            is_leader[idx + 1] = true;
        }
    }

    let mut blocks = Vec::new();
    let mut insn_to_block = vec![0usize; n];
    let mut start = 0usize;
    while start < n {
        let mut end = start;
        while end + 1 < n && !is_leader[end + 1] {
            end += 1;
        }
        let b_id = blocks.len();
        for item in &mut insn_to_block[start..=end] {
            *item = b_id;
        }
        blocks.push(BasicBlock {
            start_idx: start,
            end_idx: end,
            succs: Vec::new(),
            exc_succs: Vec::new(),
        });
        start = end + 1;
    }

    for b_id in 0..blocks.len() {
        let start_idx = blocks[b_id].start_idx;
        let end_idx = blocks[b_id].end_idx;
        let last = &insns[end_idx];
        let op = last.opcode;
        let mut succs = BTreeSet::new();
        if is_cond_branch(op) || op == OP_JSR || op == OP_JSR_W {
            if let Some(target) = branch_target_bci(last) {
                if let Some(&t_idx) = bci_to_idx.get(&target) {
                    succs.insert(insn_to_block[t_idx]);
                }
            }
            if end_idx + 1 < n {
                succs.insert(insn_to_block[end_idx + 1]);
            }
        } else if is_uncond_branch(op) {
            if let Some(target) = branch_target_bci(last) {
                if let Some(&t_idx) = bci_to_idx.get(&target) {
                    succs.insert(insn_to_block[t_idx]);
                }
            }
        } else if is_switch(op) {
            for target in switch_targets_bci(last) {
                if let Some(&t_idx) = bci_to_idx.get(&target) {
                    succs.insert(insn_to_block[t_idx]);
                }
            }
        } else if !is_return_or_throw(op) && end_idx + 1 < n {
            succs.insert(insn_to_block[end_idx + 1]);
        }
        blocks[b_id].succs = succs.into_iter().collect();

        if !exception_table.is_empty() {
            let blk_start_bci = insns[start_idx].bci;
            let blk_end_bci = insns[end_idx].bci;
            let mut exc_succs = BTreeSet::new();
            for ex in exception_table {
                let ex_start = u32::from(ex.start_pc);
                let ex_end = u32::from(ex.end_pc);
                if ex_start < ex_end && blk_start_bci < ex_end && blk_end_bci >= ex_start {
                    if let Some(&h_idx) = bci_to_idx.get(&u32::from(ex.handler_pc)) {
                        exc_succs.insert(insn_to_block[h_idx]);
                    }
                }
            }
            blocks[b_id].exc_succs = exc_succs.into_iter().collect();
        }
    }

    (blocks, insn_to_block)
}

fn local_load_slot(insn: &Instruction) -> Option<(u16, bool)> {
    match insn.opcode {
        OP_ILOAD | OP_FLOAD | OP_ALOAD => match insn.operand {
            Operand::Local(idx) => Some((idx, false)),
            Operand::UByte(idx) => Some((u16::from(idx), false)),
            _ => None,
        },
        OP_LLOAD | OP_DLOAD => match insn.operand {
            Operand::Local(idx) => Some((idx, true)),
            Operand::UByte(idx) => Some((u16::from(idx), true)),
            _ => None,
        },
        op if (OP_ILOAD_0..=OP_ILOAD_3).contains(&op) => Some((u16::from(op - OP_ILOAD_0), false)),
        op if (OP_LLOAD_0..=OP_LLOAD_3).contains(&op) => Some((u16::from(op - OP_LLOAD_0), true)),
        op if (OP_FLOAD_0..=OP_FLOAD_3).contains(&op) => Some((u16::from(op - OP_FLOAD_0), false)),
        op if (OP_DLOAD_0..=OP_DLOAD_3).contains(&op) => Some((u16::from(op - OP_DLOAD_0), true)),
        op if (OP_ALOAD_0..=OP_ALOAD_3).contains(&op) => Some((u16::from(op - OP_ALOAD_0), false)),
        _ => None,
    }
}

fn local_store_slot(insn: &Instruction) -> Option<u16> {
    match insn.opcode {
        OP_ISTORE | OP_LSTORE | OP_FSTORE | OP_DSTORE | OP_ASTORE => match insn.operand {
            Operand::Local(idx) => Some(idx),
            Operand::UByte(idx) => Some(u16::from(idx)),
            _ => None,
        },
        op if (OP_ISTORE_0..=OP_ISTORE_3).contains(&op) => Some(u16::from(op - OP_ISTORE_0)),
        op if (OP_LSTORE_0..=OP_LSTORE_3).contains(&op) => Some(u16::from(op - OP_LSTORE_0)),
        op if (OP_FSTORE_0..=OP_FSTORE_3).contains(&op) => Some(u16::from(op - OP_FSTORE_0)),
        op if (OP_DSTORE_0..=OP_DSTORE_3).contains(&op) => Some(u16::from(op - OP_DSTORE_0)),
        op if (OP_ASTORE_0..=OP_ASTORE_3).contains(&op) => Some(u16::from(op - OP_ASTORE_0)),
        _ => None,
    }
}

fn origin_to_lock(origin: &ValOrigin, fallback_bci: u32) -> LockId {
    match origin {
        ValOrigin::This(cls) => LockId::This(cls.clone()),
        ValOrigin::Field(o, n, d) => LockId::Field(o.clone(), n.clone(), d.clone()),
        ValOrigin::Param(ty, slot) => LockId::Param(ty.clone(), *slot),
        ValOrigin::ClassObj(c) => LockId::ClassLock(c.clone()),
        _ => LockId::Opaque(fallback_bci),
    }
}

#[derive(Clone, Debug)]
struct CallEvent {
    bci: u32,
    line: Option<u16>,
    owner: String,
    name: String,
    descriptor: String,
    /// Invoke opcode (static/special/virtual/interface/dynamic), used for call-target resolution.
    opcode: u8,
    receiver_origin: Option<ValOrigin>,
    held_locks: Vec<LockId>,
    must_held_locks: Vec<LockId>,
}

#[derive(Clone, Debug)]
struct LockAcquireEvent {
    bci: u32,
    line: Option<u16>,
    lock: LockId,
    held_before: Vec<LockId>,
    must_held_before: Vec<LockId>,
}

struct DomTree {
    #[allow(dead_code)]
    ipdom: Vec<usize>,
    tin: Vec<u32>,
    tout: Vec<u32>,
}

impl DomTree {
    fn contains(&self, b: usize) -> bool {
        b < self.tin.len() && self.tin[b] != 0
    }

    fn dominates(&self, a: usize, b: usize) -> bool {
        self.contains(a)
            && self.contains(b)
            && self.tin[a] <= self.tin[b]
            && self.tout[b] <= self.tout[a]
    }
}

fn compute_chk_dom_tree(
    num_nodes: usize,
    root: usize,
    graph_succs: &[Vec<usize>],
    graph_preds: &[Vec<usize>],
) -> DomTree {
    if num_nodes == 0 || root >= num_nodes {
        return DomTree {
            ipdom: Vec::new(),
            tin: Vec::new(),
            tout: Vec::new(),
        };
    }

    // Iterative DFS for reverse postorder from `root`.
    let mut visited = vec![false; num_nodes];
    let mut postorder = Vec::with_capacity(num_nodes);
    let mut dfs_stack = vec![(root, 0usize)];
    visited[root] = true;
    while let Some(&mut (u, ref mut si)) = dfs_stack.last_mut() {
        if *si < graph_succs[u].len() {
            let v = graph_succs[u][*si];
            *si += 1;
            if !visited[v] {
                visited[v] = true;
                dfs_stack.push((v, 0));
            }
        } else {
            postorder.push(u);
            dfs_stack.pop();
        }
    }
    postorder.reverse();
    let rpo_order = postorder;
    let mut rpo_num = vec![usize::MAX; num_nodes];
    for (pos, &node) in rpo_order.iter().enumerate() {
        rpo_num[node] = pos;
    }

    let mut ipdom = vec![usize::MAX; num_nodes];
    ipdom[root] = root;

    fn intersect(mut f1: usize, mut f2: usize, ipdom: &[usize], rpo_num: &[usize]) -> usize {
        while f1 != f2 {
            while rpo_num[f1] > rpo_num[f2] {
                f1 = ipdom[f1];
            }
            while rpo_num[f2] > rpo_num[f1] {
                f2 = ipdom[f2];
            }
        }
        f1
    }

    let mut changed = true;
    while changed {
        changed = false;
        for &b in rpo_order.iter().skip(1) {
            let mut new_idom = usize::MAX;
            for &p in &graph_preds[b] {
                if ipdom[p] != usize::MAX {
                    if new_idom == usize::MAX {
                        new_idom = p;
                    } else {
                        new_idom = intersect(p, new_idom, &ipdom, &rpo_num);
                    }
                }
            }
            if new_idom != usize::MAX && ipdom[b] != new_idom {
                ipdom[b] = new_idom;
                changed = true;
            }
        }
    }

    let mut children = vec![Vec::new(); num_nodes];
    for b in 0..num_nodes {
        if b != root && ipdom[b] != usize::MAX {
            children[ipdom[b]].push(b);
        }
    }

    let mut tin = vec![0u32; num_nodes];
    let mut tout = vec![0u32; num_nodes];
    let mut timer = 1u32;
    tin[root] = timer;
    let mut euler_stack = vec![(root, 0usize)];
    while let Some(&mut (u, ref mut ci)) = euler_stack.last_mut() {
        if *ci < children[u].len() {
            let v = children[u][*ci];
            *ci += 1;
            timer += 1;
            tin[v] = timer;
            euler_stack.push((v, 0));
        } else {
            tout[u] = timer;
            euler_stack.pop();
        }
    }

    DomTree { ipdom, tin, tout }
}

#[inline]
fn bitset_contains(row: &[u64], bit: usize) -> bool {
    let w = bit >> 6;
    w < row.len() && (row[w] & (1u64 << (bit & 63))) != 0
}

fn compute_reach_bitsets(blocks: &[BasicBlock], pass: &[bool]) -> Vec<Vec<u64>> {
    let b_cnt = blocks.len();
    let words = b_cnt.div_ceil(64);
    let mut reach = vec![vec![0u64; words]; b_cnt];
    if b_cnt == 0 {
        return reach;
    }
    for (u, blk) in blocks.iter().enumerate() {
        for &s in &blk.succs {
            reach[u][s >> 6] |= 1u64 << (s & 63);
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for u in (0..b_cnt).rev() {
            for &s in &blocks[u].succs {
                if s != u && pass[s] {
                    let (u_row, s_row) = if u < s {
                        let (left, right) = reach.split_at_mut(s);
                        (&mut left[u], &right[0])
                    } else {
                        let (left, right) = reach.split_at_mut(u);
                        (&mut right[0], &left[s])
                    };
                    for w in 0..words {
                        let before = u_row[w];
                        let after = before | s_row[w];
                        if after != before {
                            u_row[w] = after;
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    reach
}

fn is_instance_monitor(
    lock: &LockId,
    prog: &ProgramIndex<'_>,
    static_field_reads: &HashSet<(String, String, String)>,
) -> bool {
    match lock {
        LockId::This(_) => true,
        LockId::Field(owner, name, desc) => match prog.resolve_field_flags(owner, name, desc) {
            Some((_, flags)) => (flags & ACC_STATIC) == 0,
            None => !static_field_reads.contains(&(owner.clone(), name.clone(), desc.clone())),
        },
        LockId::ClassLock(_) | LockId::Param(..) | LockId::Opaque(..) => false,
    }
}

struct CfgAnalysis {
    reach_any: Vec<Vec<u64>>,
    reach_unlocked: Vec<Vec<u64>>,
    reach_static_unlocked: Vec<Vec<u64>>,
    reach_locked: Vec<Vec<u64>>,
    dom: DomTree,
    pdom: DomTree,
}

impl CfgAnalysis {
    fn build(
        insns: &[Instruction],
        blocks: &[BasicBlock],
        min_lock_depth: &[usize],
        min_static_lock_depth: &[usize],
    ) -> Self {
        let b_cnt = blocks.len();
        if b_cnt == 0 {
            return Self {
                reach_any: Vec::new(),
                reach_unlocked: Vec::new(),
                reach_static_unlocked: Vec::new(),
                reach_locked: Vec::new(),
                dom: DomTree {
                    ipdom: Vec::new(),
                    tin: Vec::new(),
                    tout: Vec::new(),
                },
                pdom: DomTree {
                    ipdom: Vec::new(),
                    tin: Vec::new(),
                    tout: Vec::new(),
                },
            };
        }

        let mut preds = vec![Vec::new(); b_cnt];
        let mut succs = vec![Vec::new(); b_cnt];
        for (u, blk) in blocks.iter().enumerate() {
            succs[u] = blk.succs.clone();
            for &v in &blk.succs {
                preds[v].push(u);
            }
        }

        let dom = compute_chk_dom_tree(b_cnt, 0, &succs, &preds);

        let v_exit = b_cnt;
        let mut rev_succs = vec![Vec::new(); b_cnt + 1];
        let mut rev_preds = vec![Vec::new(); b_cnt + 1];
        for (u, blk) in blocks.iter().enumerate() {
            rev_succs[u] = preds[u].clone();
            rev_preds[u] = succs[u].clone();
            if is_return_or_throw(insns[blk.end_idx].opcode) {
                rev_succs[v_exit].push(u);
                rev_preds[u].push(v_exit);
            }
        }
        let pdom = compute_chk_dom_tree(b_cnt + 1, v_exit, &rev_succs, &rev_preds);

        let pass_all = vec![true; b_cnt];
        let pass_unlocked: Vec<bool> = blocks
            .iter()
            .map(|b| (b.start_idx..=b.end_idx).all(|idx| min_lock_depth[idx] == 0))
            .collect();
        let pass_static_unlocked: Vec<bool> = blocks
            .iter()
            .map(|b| (b.start_idx..=b.end_idx).all(|idx| min_static_lock_depth[idx] == 0))
            .collect();
        let pass_locked: Vec<bool> = blocks
            .iter()
            .map(|b| (b.start_idx..=b.end_idx).all(|idx| min_lock_depth[idx] > 0))
            .collect();

        let reach_any = compute_reach_bitsets(blocks, &pass_all);
        let reach_unlocked = compute_reach_bitsets(blocks, &pass_unlocked);
        let reach_static_unlocked = compute_reach_bitsets(blocks, &pass_static_unlocked);
        let reach_locked = compute_reach_bitsets(blocks, &pass_locked);

        Self {
            reach_any,
            reach_unlocked,
            reach_static_unlocked,
            reach_locked,
            dom,
            pdom,
        }
    }

    /// Update lock-filtered reachability after `inherit_caller_entry_locks` increments every
    /// instruction's `min_lock_depth` by 1 (so no instruction remains unlocked).
    fn mark_all_locked(&mut self, blocks: &[BasicBlock]) {
        let b_cnt = blocks.len();
        let words = b_cnt.div_ceil(64);
        self.reach_unlocked = vec![vec![0u64; words]; b_cnt];
        for (u, blk) in blocks.iter().enumerate() {
            for &s in &blk.succs {
                self.reach_unlocked[u][s >> 6] |= 1u64 << (s & 63);
            }
        }
        self.reach_locked = self.reach_any.clone();
    }

    /// Update static-lock-filtered reachability after `inherit_caller_entry_locks` increments
    /// every instruction's `min_static_lock_depth` by 1.
    fn mark_all_static_locked(&mut self, blocks: &[BasicBlock]) {
        let b_cnt = blocks.len();
        let words = b_cnt.div_ceil(64);
        self.reach_static_unlocked = vec![vec![0u64; words]; b_cnt];
        for (u, blk) in blocks.iter().enumerate() {
            for &s in &blk.succs {
                self.reach_static_unlocked[u][s >> 6] |= 1u64 << (s & 63);
            }
        }
    }
}

struct AnalyzedMethod<'a> {
    cv: &'a ClassView<'a>,
    method: &'a MethodView<'a>,
    code: &'a CodeView<'a>,
    insns: Vec<Instruction>,
    bci_to_idx: HashMap<u32, usize>,
    blocks: Vec<BasicBlock>,
    insn_to_block: Vec<usize>,
    /// Minimum observed lock depth at each instruction index.
    min_lock_depth: Vec<usize>,
    /// Minimum observed class/static-protecting lock depth at each instruction index.
    min_static_lock_depth: Vec<usize>,
    /// Operand producer BCIs consumed by each instruction index.
    consumed_producers: Vec<BTreeSet<u32>>,
    /// Top/stored value origin consumed by conditional branch, PUTFIELD/PUTSTATIC, or call.
    operand_origins: Vec<Vec<ValOrigin>>,
    /// Objectref/receiver producer BCIs for GETFIELD, PUTFIELD, and instance invoke instructions.
    receiver_producers: HashMap<usize, BTreeSet<u32>>,
    /// Non-receiver call arguments `(origin, producers)` in left-to-right order per invoke idx.
    call_args: HashMap<usize, Vec<(ValOrigin, BTreeSet<u32>)>>,
    /// Constant integer / nullness metadata for call arguments per invoke idx.
    call_arg_consts: HashMap<usize, Vec<(Option<i64>, Option<bool>)>>,
    /// Lock acquisitions recorded with their held-locks context.
    lock_acquires: Vec<LockAcquireEvent>,
    /// Call sites recorded with receiver origin and held-locks context.
    calls: Vec<CallEvent>,
    /// Precomputed CFG reachability bitsets, forward dominators, and post-dominators.
    cfg_analysis: CfgAnalysis,
}

fn analyze_method_for_detectors<'a>(
    prog: &ProgramIndex<'_>,
    cv: &'a ClassView<'a>,
    method: &'a MethodView<'a>,
    code: &'a CodeView<'a>,
) -> Result<AnalyzedMethod<'a>> {
    let insns = code.decode_instructions()?;
    let mut bci_to_idx = HashMap::with_capacity(insns.len());
    for (idx, insn) in insns.iter().enumerate() {
        bci_to_idx.insert(insn.bci, idx);
    }

    let (blocks, insn_to_block) = build_cfg(&insns, &bci_to_idx, &code.exception_table);
    let is_static = (method.access_flags & ACC_STATIC) != 0;
    let is_sync = (method.access_flags & ACC_SYNCHRONIZED) != 0;
    let this_cls = s(&cv.this_class).to_string();
    let param_types = parse_param_slot_types(s(&method.descriptor), is_static);

    let mut init_locals = BTreeMap::new();
    if !is_static {
        init_locals.insert(0, AbsVal::new(0, ValOrigin::This(this_cls.clone()), false));
    }
    for (slot, ty) in param_types {
        let cat2 = ty == "J" || ty == "D";
        init_locals.insert(slot, AbsVal::new(0, ValOrigin::Param(ty, slot), cat2));
    }
    let mut init_locks = Vec::new();
    if is_sync {
        init_locks.push(if is_static {
            LockId::ClassLock(this_cls.clone())
        } else {
            LockId::This(this_cls.clone())
        });
    }

    let mut static_field_reads: HashSet<(String, String, String)> = HashSet::new();
    for insn in &insns {
        if insn.opcode == OP_GETSTATIC {
            if let Some((owner, name, desc)) = field_ref_target(cv, insn) {
                static_field_reads.insert((owner, name, desc));
            }
        }
    }

    let mut min_lock_depth = vec![usize::MAX; insns.len()];
    let mut min_static_lock_depth = vec![usize::MAX; insns.len()];
    let mut consumed_producers = vec![BTreeSet::new(); insns.len()];
    let mut operand_origins = vec![Vec::new(); insns.len()];
    let mut receiver_producers: HashMap<usize, BTreeSet<u32>> = HashMap::new();
    let mut call_args: HashMap<usize, Vec<(ValOrigin, BTreeSet<u32>)>> = HashMap::new();
    let mut call_arg_consts: HashMap<usize, Vec<(Option<i64>, Option<bool>)>> = HashMap::new();
    let mut lock_acquires: Vec<LockAcquireEvent> = Vec::new();
    let mut calls: Vec<CallEvent> = Vec::new();
    let mut recorded_acquires: HashMap<(u32, LockId, Vec<LockId>), usize> = HashMap::new();

    if !blocks.is_empty() {
        let mut block_in: Vec<Option<BlockState>> = vec![None; blocks.len()];
        let init_may_locks: Vec<(LockId, u16)> =
            init_locks.iter().map(|l| (l.clone(), 1)).collect();
        block_in[0] = Some(BlockState {
            stack: Vec::new(),
            locals: init_locals,
            held_locks: init_locks,
            must_held_locks: init_may_locks.clone(),
            may_held_locks: init_may_locks,
            speculative_try_locks: BTreeMap::new(),
        });

        let mut visits = vec![0usize; blocks.len()];
        let mut worklist = VecDeque::new();
        worklist.push_back(0usize);

        while let Some(b_id) = worklist.pop_front() {
            let Some(mut st) = block_in[b_id].clone() else {
                continue;
            };
            let blk = &blocks[b_id];
            let static_depth = st
                .held_locks
                .iter()
                .filter(|l| !is_instance_monitor(l, prog, &static_field_reads))
                .count();
            let lock_depth_decreased = st.held_locks.len() < min_lock_depth[blk.start_idx]
                || static_depth < min_static_lock_depth[blk.start_idx];
            if (visits[b_id] >= 32 && !lock_depth_decreased) || visits[b_id] >= 64 {
                continue;
            }
            visits[b_id] += 1;

            let mut branch_actions = (BranchLockAction::None, BranchLockAction::None);

            for idx in blk.start_idx..=blk.end_idx {
                let insn = &insns[idx];
                let op = insn.opcode;
                let bci = insn.bci;
                min_lock_depth[idx] = min_lock_depth[idx].min(st.held_locks.len());
                let curr_static_depth = st
                    .held_locks
                    .iter()
                    .filter(|l| !is_instance_monitor(l, prog, &static_field_reads))
                    .count();
                min_static_lock_depth[idx] = min_static_lock_depth[idx].min(curr_static_depth);

                if let Some((slot, is_cat2)) = local_load_slot(insn) {
                    let mut val = st
                        .locals
                        .get(&slot)
                        .cloned()
                        .unwrap_or_else(|| AbsVal::new(bci, ValOrigin::Other, is_cat2));
                    consumed_producers[idx].extend(&val.producers);
                    val.producers.insert(bci);
                    st.stack.push(val);
                    continue;
                }

                if let Some(slot) = local_store_slot(insn) {
                    if let Some(mut val) = st.stack.pop() {
                        consumed_producers[idx].extend(&val.producers);
                        operand_origins[idx].push(val.origin.clone());
                        val.producers.insert(bci);
                        st.locals.insert(slot, val);
                    }
                    continue;
                }

                match op {
                    OP_NOP => {}
                    OP_ACONST_NULL..=OP_SIPUSH => {
                        let is_cat2 = matches!(op, 0x09 | 0x0A | 0x0E | 0x0F);
                        let const_val = match (op, &insn.operand) {
                            (0x02..=0x08, _) => Some(i64::from(op) - 3),
                            (0x09, _) => Some(0),
                            (0x0A, _) => Some(1),
                            (0x10, Operand::Byte(v)) => Some(i64::from(*v)),
                            (0x11, Operand::Short(v)) => Some(i64::from(*v)),
                            _ => None,
                        };
                        if let Some(c) = const_val {
                            st.stack.push(AbsVal::const_int(bci, c, is_cat2));
                        } else if op == OP_ACONST_NULL {
                            st.stack
                                .push(AbsVal::new(bci, ValOrigin::Other, is_cat2).with_const_null(true));
                        } else {
                            st.stack.push(AbsVal::new(bci, ValOrigin::Other, is_cat2));
                        }
                    }
                    OP_LDC | OP_LDC_W => {
                        let (origin, non_null) = match insn.operand {
                            Operand::CpIndex(cp_idx) => {
                                if let Ok(cls) = cv.cp.class_name(cp_idx) {
                                    (ValOrigin::ClassObj(cls.into_owned()), true)
                                } else {
                                    (ValOrigin::Other, cv.cp.string_const(cp_idx).is_ok())
                                }
                            }
                            _ => (ValOrigin::Other, false),
                        };
                        let av = AbsVal::new(bci, origin, false);
                        st.stack.push(if non_null {
                            av.with_const_null(false)
                        } else {
                            av
                        });
                    }
                    OP_LDC2_W => {
                        st.stack.push(AbsVal::new(bci, ValOrigin::Other, true));
                    }
                    op if is_array_load(op) => {
                        for _ in 0..2 {
                            if let Some(v) = st.stack.pop() {
                                consumed_producers[idx].extend(v.producers);
                            }
                        }
                        st.stack.push(AbsVal::new(
                            bci,
                            ValOrigin::Other,
                            op == OP_LALOAD || op == OP_DALOAD,
                        ));
                    }
                    op if is_array_store(op) => {
                        for _ in 0..3 {
                            if let Some(v) = st.stack.pop() {
                                consumed_producers[idx].extend(v.producers);
                            }
                        }
                    }
                    OP_POP => {
                        let _ = st.stack.pop();
                    }
                    OP_POP2 => {
                        if let Some(v1) = st.stack.pop() {
                            if !v1.is_cat2 {
                                let _ = st.stack.pop();
                            }
                        }
                    }
                    OP_DUP => {
                        if let Some(v1) = st.stack.last().cloned() {
                            st.stack.push(v1);
                        }
                    }
                    OP_DUP_X1 => {
                        if let (Some(v1), Some(v2)) = (st.stack.pop(), st.stack.pop()) {
                            st.stack.push(v1.clone());
                            st.stack.push(v2);
                            st.stack.push(v1);
                        }
                    }
                    OP_DUP_X2 => {
                        if let (Some(v1), Some(v2)) = (st.stack.pop(), st.stack.pop()) {
                            if v2.is_cat2 {
                                st.stack.push(v1.clone());
                                st.stack.push(v2);
                                st.stack.push(v1);
                            } else if let Some(v3) = st.stack.pop() {
                                st.stack.push(v1.clone());
                                st.stack.push(v3);
                                st.stack.push(v2);
                                st.stack.push(v1);
                            } else {
                                st.stack.push(v2);
                                st.stack.push(v1);
                            }
                        }
                    }
                    OP_DUP2 => {
                        if let Some(v1) = st.stack.pop() {
                            if v1.is_cat2 {
                                st.stack.push(v1.clone());
                                st.stack.push(v1);
                            } else if let Some(v2) = st.stack.pop() {
                                st.stack.push(v2.clone());
                                st.stack.push(v1.clone());
                                st.stack.push(v2);
                                st.stack.push(v1);
                            } else {
                                st.stack.push(v1.clone());
                                st.stack.push(v1);
                            }
                        }
                    }
                    OP_DUP2_X1 => {
                        if let (Some(v1), Some(v2)) = (st.stack.pop(), st.stack.pop()) {
                            if v1.is_cat2 {
                                st.stack.push(v1.clone());
                                st.stack.push(v2);
                                st.stack.push(v1);
                            } else if let Some(v3) = st.stack.pop() {
                                st.stack.push(v2.clone());
                                st.stack.push(v1.clone());
                                st.stack.push(v3);
                                st.stack.push(v2);
                                st.stack.push(v1);
                            }
                        }
                    }
                    OP_DUP2_X2 => {
                        if let Some(v1) = st.stack.pop() {
                            if let Some(v2) = st.stack.pop() {
                                if v1.is_cat2 && v2.is_cat2 {
                                    // Form 4: ..., v2, v1 -> ..., v1, v2, v1
                                    st.stack.push(v1.clone());
                                    st.stack.push(v2);
                                    st.stack.push(v1);
                                } else if v1.is_cat2 && !v2.is_cat2 {
                                    // Form 2: ..., v3, v2, v1 -> ..., v1, v3, v2, v1
                                    if let Some(v3) = st.stack.pop() {
                                        st.stack.push(v1.clone());
                                        st.stack.push(v3);
                                        st.stack.push(v2);
                                        st.stack.push(v1);
                                    } else {
                                        st.stack.push(v2);
                                        st.stack.push(v1);
                                    }
                                } else if !v1.is_cat2 && !v2.is_cat2 {
                                    if let Some(v3) = st.stack.pop() {
                                        if v3.is_cat2 {
                                            // Form 3: ..., v3, v2, v1 -> ..., v2, v1, v3, v2, v1
                                            st.stack.push(v2.clone());
                                            st.stack.push(v1.clone());
                                            st.stack.push(v3);
                                            st.stack.push(v2);
                                            st.stack.push(v1);
                                        } else if let Some(v4) = st.stack.pop() {
                                            // Form 1: ..., v4, v3, v2, v1 -> ..., v2, v1, v4, v3, v2, v1
                                            st.stack.push(v2.clone());
                                            st.stack.push(v1.clone());
                                            st.stack.push(v4);
                                            st.stack.push(v3);
                                            st.stack.push(v2);
                                            st.stack.push(v1);
                                        } else {
                                            st.stack.push(v3);
                                            st.stack.push(v2);
                                            st.stack.push(v1);
                                        }
                                    } else {
                                        st.stack.push(v2);
                                        st.stack.push(v1);
                                    }
                                } else {
                                    st.stack.push(v2);
                                    st.stack.push(v1);
                                }
                            } else {
                                st.stack.push(v1);
                            }
                        }
                    }
                    OP_SWAP => {
                        if let (Some(v1), Some(v2)) = (st.stack.pop(), st.stack.pop()) {
                            st.stack.push(v1);
                            st.stack.push(v2);
                        }
                    }
                    OP_IADD..=OP_LXOR => {
                        let pops = if (OP_INEG..=OP_DNEG).contains(&op) { 1 } else { 2 };
                        let mut arith_field: Option<(String, String, String)> = None;
                        let mut prods = BTreeSet::new();
                        prods.insert(bci);
                        for _ in 0..pops {
                            if let Some(v) = st.stack.pop() {
                                consumed_producers[idx].extend(&v.producers);
                                prods.extend(v.producers);
                                match v.origin {
                                    ValOrigin::Field(o, n, d) | ValOrigin::ArithOfField(o, n, d) => {
                                        arith_field = Some((o, n, d));
                                    }
                                    _ => {}
                                }
                            }
                        }
                        let is_cat2 = matches!(
                            op,
                            0x61 | 0x63
                                | 0x65
                                | 0x67
                                | 0x69
                                | 0x6B
                                | 0x6D
                                | 0x6F
                                | 0x71
                                | 0x73
                                | 0x75
                                | 0x77
                                | 0x79
                                | 0x7B
                                | 0x7D
                                | 0x7F
                                | 0x81
                                | 0x83
                        );
                        let origin = match arith_field {
                            Some((o, n, d)) => ValOrigin::ArithOfField(o, n, d),
                            None => ValOrigin::Other,
                        };
                        st.stack.push(AbsVal {
                            producers: prods,
                            origin,
                            is_cat2,
                            const_int: None,
                            const_null: None,
                            try_lock: None,
                        });
                    }
                    OP_IINC => {
                        if let Operand::Iinc { index, .. } = insn.operand {
                            if let Some(val) = st.locals.get_mut(&index) {
                                consumed_producers[idx].extend(&val.producers);
                                val.producers.insert(bci);
                                val.const_int = None;
                                val.const_null = None;
                                val.try_lock = None;
                                if let ValOrigin::Field(o, n, d) = &val.origin {
                                    val.origin =
                                        ValOrigin::ArithOfField(o.clone(), n.clone(), d.clone());
                                }
                            }
                        }
                    }
                    OP_I2L..=OP_I2S => {
                        if let Some(mut v) = st.stack.pop() {
                            consumed_producers[idx].extend(&v.producers);
                            v.producers.insert(bci);
                            v.const_int = None;
                            v.const_null = None;
                            v.try_lock = None;
                            v.is_cat2 =
                                matches!(op, OP_I2L | OP_I2D | OP_F2L | OP_F2D | OP_D2L | OP_L2D);
                            st.stack.push(v);
                        }
                    }
                    OP_LCMP..=OP_DCMPG => {
                        let mut prods = BTreeSet::new();
                        prods.insert(bci);
                        let v2 = st.stack.pop();
                        let v1 = st.stack.pop();
                        let mut try_lock = None;
                        if op == OP_LCMP {
                            if let (Some(ref a), Some(ref b)) = (&v1, &v2) {
                                try_lock = match (a.try_lock.as_ref(), b.const_int, b.try_lock.as_ref(), a.const_int) {
                                    (Some(TryLockOrigin::Stamp { lock, call_bci }), Some(0), _, _) => {
                                        Some(TryLockOrigin::StampCmp {
                                            lock: lock.clone(),
                                            call_bci: *call_bci,
                                            zero_on_right: true,
                                        })
                                    }
                                    (_, _, Some(TryLockOrigin::Stamp { lock, call_bci }), Some(0)) => {
                                        Some(TryLockOrigin::StampCmp {
                                            lock: lock.clone(),
                                            call_bci: *call_bci,
                                            zero_on_right: false,
                                        })
                                    }
                                    _ => None,
                                };
                            }
                        }
                        for v in [v2, v1].into_iter().flatten() {
                            consumed_producers[idx].extend(&v.producers);
                            prods.extend(v.producers);
                        }
                        st.stack.push(AbsVal {
                            producers: prods,
                            origin: ValOrigin::Other,
                            is_cat2: false,
                            const_int: None,
                            const_null: None,
                            try_lock,
                        });
                    }
                    op if (OP_IFEQ..=OP_IFLE).contains(&op)
                        || op == OP_IFNULL
                        || op == OP_IFNONNULL =>
                    {
                        if let Some(v) = st.stack.pop() {
                            if idx == blk.end_idx {
                                branch_actions = eval_single_try_lock_branch(op, &v);
                            }
                            consumed_producers[idx].extend(v.producers);
                            operand_origins[idx].push(v.origin);
                        }
                    }
                    op if (OP_IF_ICMPEQ..=OP_IF_ACMPNE).contains(&op) => {
                        let v2 = st.stack.pop();
                        let v1 = st.stack.pop();
                        if idx == blk.end_idx {
                            if let (Some(ref a), Some(ref b)) = (&v1, &v2) {
                                branch_actions = eval_icmp_try_lock_branch(op, a, b);
                            }
                        }
                        for v in [v2, v1].into_iter().flatten() {
                            consumed_producers[idx].extend(v.producers);
                            operand_origins[idx].push(v.origin);
                        }
                    }
                    OP_TABLESWITCH | OP_LOOKUPSWITCH => {
                        if let Some(v) = st.stack.pop() {
                            consumed_producers[idx].extend(v.producers);
                        }
                    }
                    op if (OP_IRETURN..0xB1).contains(&op) || op == OP_ATHROW => {
                        if let Some(v) = st.stack.pop() {
                            consumed_producers[idx].extend(v.producers);
                        }
                    }
                    OP_GETSTATIC => {
                        if let Some((owner, name, desc)) = field_ref_target(cv, insn) {
                            st.stack.push(AbsVal::new(
                                bci,
                                ValOrigin::Field(owner, name, desc.clone()),
                                is_cat2_desc(&desc),
                            ));
                        } else {
                            st.stack.push(AbsVal::new(bci, ValOrigin::Other, false));
                        }
                    }
                    OP_PUTSTATIC => {
                        if let Some(v) = st.stack.pop() {
                            consumed_producers[idx].extend(v.producers);
                            operand_origins[idx].push(v.origin);
                        }
                    }
                    OP_GETFIELD => {
                        if let Some(obj) = st.stack.pop() {
                            consumed_producers[idx].extend(&obj.producers);
                            receiver_producers
                                .entry(idx)
                                .or_default()
                                .extend(obj.producers);
                            operand_origins[idx].push(obj.origin);
                        }
                        if let Some((owner, name, desc)) = field_ref_target(cv, insn) {
                            st.stack.push(AbsVal::new(
                                bci,
                                ValOrigin::Field(owner, name, desc.clone()),
                                is_cat2_desc(&desc),
                            ));
                        } else {
                            st.stack.push(AbsVal::new(bci, ValOrigin::Other, false));
                        }
                    }
                    OP_PUTFIELD => {
                        let val_pop = st.stack.pop();
                        let obj_pop = st.stack.pop();
                        if let Some(v) = val_pop {
                            consumed_producers[idx].extend(v.producers);
                            operand_origins[idx].push(v.origin);
                        }
                        if let Some(o) = obj_pop {
                            consumed_producers[idx].extend(&o.producers);
                            receiver_producers
                                .entry(idx)
                                .or_default()
                                .extend(o.producers);
                            operand_origins[idx].push(o.origin);
                        }
                    }
                    op if is_invoke(op) => {
                        let target = invoke_target(cv, insn);
                        let callsite_desc = if op == OP_INVOKEDYNAMIC {
                            invoke_dynamic_descriptor(cv, insn)
                        } else {
                            target.as_ref().map(|(_, _, d)| d.clone())
                        };
                        let has_receiver = op != OP_INVOKESTATIC && op != OP_INVOKEDYNAMIC;
                        let param_cnt = callsite_desc
                            .as_deref()
                            .map(desc_param_count)
                            .unwrap_or(0);
                        let mut popped = Vec::new();
                        for _ in 0..(param_cnt + usize::from(has_receiver)) {
                            if let Some(v) = st.stack.pop() {
                                consumed_producers[idx].extend(&v.producers);
                                popped.push(v);
                            }
                        }
                        popped.reverse();
                        let recv_origin = if has_receiver {
                            if let Some(first) = popped.first() {
                                receiver_producers
                                    .entry(idx)
                                    .or_default()
                                    .extend(&first.producers);
                                Some(first.origin.clone())
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(ro) = &recv_origin {
                            operand_origins[idx].push(ro.clone());
                        }
                        let args: Vec<(ValOrigin, BTreeSet<u32>)> = popped
                            .iter()
                            .skip(usize::from(has_receiver))
                            .map(|v| (v.origin.clone(), v.producers.clone()))
                            .collect();
                        let arg_consts: Vec<(Option<i64>, Option<bool>)> = popped
                            .iter()
                            .skip(usize::from(has_receiver))
                            .map(|v| (v.const_int, v.const_null))
                            .collect();
                        match call_args.get_mut(&idx) {
                            None => {
                                call_args.insert(idx, args);
                            }
                            Some(existing) if existing.len() == args.len() => {
                                for (e, a) in existing.iter_mut().zip(args) {
                                    e.1.extend(a.1);
                                    if e.0 != a.0 && e.0 != ValOrigin::Other {
                                        e.0 = ValOrigin::Other;
                                    }
                                }
                            }
                            Some(existing) => {
                                *existing = args;
                            }
                        }
                        match call_arg_consts.get_mut(&idx) {
                            None => {
                                call_arg_consts.insert(idx, arg_consts);
                            }
                            Some(existing) if existing.len() == arg_consts.len() => {
                                for (e, a) in existing.iter_mut().zip(arg_consts) {
                                    if e.0 != a.0 {
                                        e.0 = None;
                                    }
                                    if e.1 != a.1 {
                                        e.1 = None;
                                    }
                                }
                            }
                            Some(existing) => {
                                *existing = arg_consts;
                            }
                        }

                        let mut ret_try_lock: Option<TryLockOrigin> = None;
                        if let Some((owner, name, desc)) = &target {
                            let may_held_before = may_held_ids(&st.may_held_locks);
                            let must_held_before = must_held_ids(&st.must_held_locks);
                            if let Some(existing_call) = calls.iter_mut().rev().find(|c| {
                                c.bci == bci
                                    && c.receiver_origin == recv_origin
                                    && c.held_locks == may_held_before
                            }) {
                                existing_call
                                    .must_held_locks
                                    .retain(|l| must_held_before.contains(l));
                            } else {
                                calls.push(CallEvent {
                                    bci,
                                    line: code.line_for_bci(bci),
                                    owner: owner.clone(),
                                    name: name.clone(),
                                    descriptor: desc.clone(),
                                    opcode: op,
                                    receiver_origin: recv_origin.clone(),
                                    held_locks: may_held_before.clone(),
                                    must_held_locks: must_held_before.clone(),
                                });
                            }

                            if prog.is_lock_acquire(owner, name) {
                                let lock = recv_origin
                                    .as_ref()
                                    .map(|o| origin_to_lock(o, bci))
                                    .unwrap_or(LockId::Opaque(bci));
                                if !is_non_blocking_try_lock(owner, name, desc) {
                                    let acq_key =
                                        (bci, lock.clone(), may_held_before.clone());
                                    if let Some(&acq_idx) = recorded_acquires.get(&acq_key) {
                                        lock_acquires[acq_idx]
                                            .must_held_before
                                            .retain(|l| must_held_before.contains(l));
                                    } else {
                                        let acq_idx = lock_acquires.len();
                                        recorded_acquires.insert(acq_key, acq_idx);
                                        lock_acquires.push(LockAcquireEvent {
                                            bci,
                                            line: code.line_for_bci(bci),
                                            lock: lock.clone(),
                                            held_before: may_held_before,
                                            must_held_before,
                                        });
                                    }
                                }
                                if prog.is_conditional_lock_acquire(owner, name, desc) {
                                    let was_may_held = may_held_contains(&st.may_held_locks, &lock);
                                    st.speculative_try_locks
                                        .insert(lock.clone(), (bci, was_may_held));
                                    if !was_may_held {
                                        push_may_lock(&mut st.may_held_locks, &lock);
                                    }
                                    ret_try_lock = Some(if prog.is_stamped_lock_type(owner) {
                                        TryLockOrigin::Stamp {
                                            lock,
                                            call_bci: bci,
                                        }
                                    } else {
                                        TryLockOrigin::Bool {
                                            lock,
                                            call_bci: bci,
                                        }
                                    });
                                } else {
                                    st.speculative_try_locks.remove(&lock);
                                    st.held_locks.push(lock.clone());
                                    push_must_lock(&mut st.must_held_locks, &lock);
                                    push_may_lock(&mut st.may_held_locks, &lock);
                                }
                            } else if prog.is_lock_release(owner, name) {
                                let lock = recv_origin
                                    .as_ref()
                                    .map(|o| origin_to_lock(o, bci))
                                    .unwrap_or(LockId::Opaque(bci));
                                st.speculative_try_locks.remove(&lock);
                                if let Some(pos) = st.held_locks.iter().rposition(|l| l == &lock) {
                                    st.held_locks.remove(pos);
                                } else if matches!(lock, LockId::Opaque(_))
                                    || st
                                        .held_locks
                                        .last()
                                        .is_some_and(|l| matches!(l, LockId::Opaque(_)))
                                {
                                    let _ = st.held_locks.pop();
                                }
                                pop_must_lock(&mut st.must_held_locks, &lock);
                                pop_may_lock(&mut st.may_held_locks, &lock);
                            }
                        }

                        if let Some(desc_str) = callsite_desc.as_deref() {
                            let ret_ty = desc_str.rsplit(')').next().unwrap_or("V");
                            if ret_ty != "V" {
                                let ret_origin = if let (
                                    Some((owner, name, _)),
                                    Some(ValOrigin::Field(fo, fnm, fdesc)),
                                ) = (&target, recv_origin)
                                {
                                    if is_collection_cta_read(owner, name) {
                                        ValOrigin::CollectionCheck(fo, fnm, fdesc, name.clone())
                                    } else {
                                        ValOrigin::Other
                                    }
                                } else {
                                    ValOrigin::Other
                                };
                                let mut av =
                                    AbsVal::new(bci, ret_origin, is_cat2_desc(ret_ty));
                                av.try_lock = ret_try_lock;
                                st.stack.push(av);
                            }
                        }
                    }
                    OP_NEW => {
                        st.stack.push(AbsVal::new(bci, ValOrigin::Other, false).with_const_null(false));
                    }
                    OP_CHECKCAST => {
                        if let Some(mut v) = st.stack.pop() {
                            consumed_producers[idx].extend(&v.producers);
                            v.producers.insert(bci);
                            st.stack.push(v);
                        } else {
                            st.stack.push(AbsVal::new(bci, ValOrigin::Other, false));
                        }
                    }
                    OP_NEWARRAY | OP_ANEWARRAY | OP_ARRAYLENGTH | OP_INSTANCEOF => {
                        let is_new_arr = op == OP_NEWARRAY || op == OP_ANEWARRAY;
                        if let Some(v) = st.stack.pop() {
                            consumed_producers[idx].extend(v.producers);
                        }
                        let av = AbsVal::new(bci, ValOrigin::Other, false);
                        st.stack.push(if is_new_arr {
                            av.with_const_null(false)
                        } else {
                            av
                        });
                    }
                    OP_MONITORENTER => {
                        let lock = st
                            .stack
                            .pop()
                            .map(|v| {
                                consumed_producers[idx].extend(&v.producers);
                                origin_to_lock(&v.origin, bci)
                            })
                            .unwrap_or(LockId::Opaque(bci));
                        let may_held_before = may_held_ids(&st.may_held_locks);
                        let must_held_before = must_held_ids(&st.must_held_locks);
                        let acq_key = (bci, lock.clone(), may_held_before.clone());
                        if let Some(&acq_idx) = recorded_acquires.get(&acq_key) {
                            lock_acquires[acq_idx]
                                .must_held_before
                                .retain(|l| must_held_before.contains(l));
                        } else {
                            let acq_idx = lock_acquires.len();
                            recorded_acquires.insert(acq_key, acq_idx);
                            lock_acquires.push(LockAcquireEvent {
                                bci,
                                line: code.line_for_bci(bci),
                                lock: lock.clone(),
                                held_before: may_held_before,
                                must_held_before,
                            });
                        }
                        st.speculative_try_locks.remove(&lock);
                        st.held_locks.push(lock.clone());
                        push_must_lock(&mut st.must_held_locks, &lock);
                        push_may_lock(&mut st.may_held_locks, &lock);
                    }
                    OP_MONITOREXIT => {
                        let lock = st
                            .stack
                            .pop()
                            .map(|v| {
                                consumed_producers[idx].extend(&v.producers);
                                origin_to_lock(&v.origin, bci)
                            })
                            .unwrap_or(LockId::Opaque(bci));
                        st.speculative_try_locks.remove(&lock);
                        let mut popped_lock = lock.clone();
                        if let Some(pos) = st.held_locks.iter().rposition(|l| l == &lock) {
                            st.held_locks.remove(pos);
                        } else if matches!(lock, LockId::Opaque(_))
                            || st
                                .held_locks
                                .last()
                                .is_some_and(|l| matches!(l, LockId::Opaque(_)))
                        {
                            if let Some(popped) = st.held_locks.pop() {
                                popped_lock = popped;
                            }
                        }
                        if !pop_must_lock(&mut st.must_held_locks, &popped_lock)
                            && matches!(lock, LockId::Opaque(_))
                        {
                            if let Some(pos) = st
                                .must_held_locks
                                .iter()
                                .rposition(|(l, _)| matches!(l, LockId::Opaque(_)))
                            {
                                if st.must_held_locks[pos].1 > 1 {
                                    st.must_held_locks[pos].1 -= 1;
                                } else {
                                    st.must_held_locks.remove(pos);
                                }
                            }
                        }
                        pop_may_lock(&mut st.may_held_locks, &lock);
                    }
                    OP_MULTIANEWARRAY => {
                        let dims = match insn.operand {
                            Operand::MultiANewArray { dimensions, .. } => usize::from(dimensions),
                            _ => 1,
                        };
                        for _ in 0..dims {
                            if let Some(v) = st.stack.pop() {
                                consumed_producers[idx].extend(v.producers);
                            }
                        }
                        st.stack.push(AbsVal::new(bci, ValOrigin::Other, false));
                    }
                    _ => {}
                }
            }

            let last_insn = &insns[blk.end_idx];
            let (target_blk, fallthrough_blk) = if is_cond_branch(last_insn.opcode) {
                (
                    branch_target_bci(last_insn)
                        .and_then(|tbci| bci_to_idx.get(&tbci))
                        .map(|&ti| insn_to_block[ti]),
                    (blk.end_idx + 1 < insns.len()).then(|| insn_to_block[blk.end_idx + 1]),
                )
            } else {
                (None, None)
            };

            for &succ in &blk.succs {
                let mut succ_st = st.clone();
                if matches!(branch_actions, (BranchLockAction::None, BranchLockAction::None)) {
                    // Nothing conditional on tryLock changed across this branch.
                } else if Some(succ) == target_blk && Some(succ) == fallthrough_blk {
                    let mut ft_st = st.clone();
                    apply_branch_lock_action(&mut succ_st, &branch_actions.0);
                    apply_branch_lock_action(&mut ft_st, &branch_actions.1);
                    succ_st.merge_from(&ft_st);
                } else if Some(succ) == target_blk {
                    apply_branch_lock_action(&mut succ_st, &branch_actions.0);
                } else if Some(succ) == fallthrough_blk {
                    apply_branch_lock_action(&mut succ_st, &branch_actions.1);
                }
                let changed = match block_in[succ].as_mut() {
                    None => {
                        block_in[succ] = Some(succ_st);
                        true
                    }
                    Some(existing) => existing.merge_from(&succ_st),
                };
                if changed {
                    worklist.push_back(succ);
                }
            }
            for &h_blk in &blk.exc_succs {
                let handler_bci = insns[blocks[h_blk].start_idx].bci;
                let exc_st = BlockState {
                    stack: vec![AbsVal::new(handler_bci, ValOrigin::Other, false)],
                    locals: st.locals.clone(),
                    held_locks: st.held_locks.clone(),
                    must_held_locks: st.must_held_locks.clone(),
                    may_held_locks: st.may_held_locks.clone(),
                    speculative_try_locks: st.speculative_try_locks.clone(),
                };
                let changed = match block_in[h_blk].as_mut() {
                    None => {
                        block_in[h_blk] = Some(exc_st);
                        true
                    }
                    Some(existing) => existing.merge_from(&exc_st),
                };
                if changed {
                    worklist.push_back(h_blk);
                }
            }
        }
    }

    for depth in &mut min_lock_depth {
        if *depth == usize::MAX {
            *depth = usize::from(is_sync);
        }
    }
    let entry_is_static_sync = is_sync && is_static;
    for depth in &mut min_static_lock_depth {
        if *depth == usize::MAX {
            *depth = usize::from(entry_is_static_sync);
        }
    }

    let cfg_analysis = CfgAnalysis::build(&insns, &blocks, &min_lock_depth, &min_static_lock_depth);

    Ok(AnalyzedMethod {
        cv,
        method,
        code,
        insns,
        bci_to_idx,
        blocks,
        insn_to_block,
        min_lock_depth,
        min_static_lock_depth,
        consumed_producers,
        operand_origins,
        receiver_producers,
        call_args,
        call_arg_consts,
        lock_acquires,
        calls,
        cfg_analysis,
    })
}

fn cfg_reachable_between(
    am: &AnalyzedMethod<'_>,
    start_idx: usize,
    target_idx: usize,
    require_unlocked: bool,
    require_locked: bool,
    stop_idx: Option<usize>,
) -> bool {
    cfg_reachable_between_scoped(
        am,
        start_idx,
        target_idx,
        require_unlocked,
        require_locked,
        stop_idx,
        false,
    )
}

fn cfg_reachable_between_scoped(
    am: &AnalyzedMethod<'_>,
    start_idx: usize,
    target_idx: usize,
    require_unlocked: bool,
    require_locked: bool,
    stop_idx: Option<usize>,
    static_locks_only: bool,
) -> bool {
    if start_idx == target_idx {
        return true;
    }
    if require_unlocked && require_locked {
        return false;
    }
    let lock_depths = if static_locks_only {
        &am.min_static_lock_depth
    } else {
        &am.min_lock_depth
    };
    let start_blk = am.insn_to_block[start_idx];
    let target_blk = am.insn_to_block[target_idx];

    // Check remaining instructions in start_blk after start_idx.
    for idx in (start_idx + 1)..=am.blocks[start_blk].end_idx {
        if stop_idx == Some(idx) {
            return false;
        }
        if require_unlocked && lock_depths[idx] > 0 {
            return false;
        }
        if require_locked && lock_depths[idx] == 0 {
            return false;
        }
        if idx == target_idx {
            return true;
        }
    }

    // Any path entering target_blk from outside must traverse start_idx..=target_idx.
    for idx in am.blocks[target_blk].start_idx..=target_idx {
        if stop_idx == Some(idx) {
            return false;
        }
        if require_unlocked && lock_depths[idx] > 0 {
            return false;
        }
        if require_locked && lock_depths[idx] == 0 {
            return false;
        }
    }

    let reach = if require_unlocked {
        if static_locks_only {
            &am.cfg_analysis.reach_static_unlocked
        } else {
            &am.cfg_analysis.reach_unlocked
        }
    } else if require_locked {
        &am.cfg_analysis.reach_locked
    } else {
        &am.cfg_analysis.reach_any
    };
    if !bitset_contains(&reach[start_blk], target_blk) {
        return false;
    }

    let Some(stop) = stop_idx else {
        return true;
    };
    let stop_blk = am.insn_to_block[stop];
    if stop_blk == target_blk {
        // `stop` was already confirmed not to be in `target_blk.start_idx..=target_idx`.
        return true;
    }
    if !(bitset_contains(&reach[start_blk], stop_blk)
        && bitset_contains(&reach[stop_blk], target_blk))
    {
        return true;
    }

    // Rare fallback: `stop_blk` lies on some path between `start_blk` and `target_blk`.
    let mut visited = vec![false; am.blocks.len()];
    let mut queue = VecDeque::new();
    for &s_blk in &am.blocks[start_blk].succs {
        if s_blk != stop_blk && !visited[s_blk] {
            visited[s_blk] = true;
            queue.push_back(s_blk);
        }
    }
    while let Some(b_id) = queue.pop_front() {
        if b_id == target_blk {
            return true;
        }
        let blk = &am.blocks[b_id];
        let blocked = (require_unlocked
            && (blk.start_idx..=blk.end_idx).any(|i| lock_depths[i] > 0))
            || (require_locked
                && (blk.start_idx..=blk.end_idx).any(|i| lock_depths[i] == 0));
        if !blocked {
            for &s_blk in &blk.succs {
                if s_blk != stop_blk && !visited[s_blk] {
                    visited[s_blk] = true;
                    queue.push_back(s_blk);
                }
            }
        }
    }
    false
}

/// True when a return/throw is reachable from `from_idx` without passing `avoid_idx`, i.e.
/// `avoid_idx` does not post-dominate `from_idx` (exception edges are not modeled).
fn can_exit_avoiding(am: &AnalyzedMethod<'_>, from_idx: usize, avoid_idx: usize) -> bool {
    let from_blk = am.insn_to_block[from_idx];
    let avoid_blk = am.insn_to_block[avoid_idx];
    let pdom = &am.cfg_analysis.pdom;

    if from_blk == avoid_blk {
        if from_idx < avoid_idx {
            return false;
        }
        if from_idx < am.blocks[from_blk].end_idx
            && is_return_or_throw(am.insns[am.blocks[from_blk].end_idx].opcode)
        {
            return true;
        }
        return am.blocks[from_blk]
            .succs
            .iter()
            .any(|&s| s != avoid_blk && pdom.contains(s) && !pdom.dominates(avoid_blk, s));
    }

    pdom.contains(from_blk) && !pdom.dominates(avoid_blk, from_blk)
}

/// True when any producer BCI in `initial_prods` is (transitively, through `consumed_producers`)
/// derived from `src_bci`.
fn producers_depend_on(
    am: &AnalyzedMethod<'_>,
    initial_prods: &BTreeSet<u32>,
    src_bci: u32,
) -> bool {
    let mut stack: Vec<u32> = initial_prods.iter().copied().collect();
    let mut seen = HashSet::new();
    while let Some(bci) = stack.pop() {
        if bci == src_bci {
            return true;
        }
        if !seen.insert(bci) || seen.len() > 512 {
            continue;
        }
        if let Some(&p_idx) = am.bci_to_idx.get(&bci) {
            stack.extend(am.consumed_producers[p_idx].iter().copied());
        }
    }
    false
}

/// True when the value consumed at `idx` is (transitively, through operand producers and
/// locals) computed from the value produced at `src_bci`.
fn value_depends_on(am: &AnalyzedMethod<'_>, idx: usize, src_bci: u32) -> bool {
    producers_depend_on(am, &am.consumed_producers[idx], src_bci)
}

/// True when every path from method entry to `r_idx` passes an atomic CAS (or `tryLock`) whose
/// successful branch dominates and exclusively controls the protected region starting at `r_idx`
/// (rejecting cases where both branch arms reconverge before `r_idx` or only the failing arm reaches it).
fn cas_guard_dominates(am: &AnalyzedMethod<'_>, prog: &ProgramIndex<'_>, r_idx: usize) -> bool {
    if am.insns.is_empty() {
        return false;
    }
    let r_blk = am.insn_to_block[r_idx];
    if !am.cfg_analysis.dom.contains(r_blk) {
        return true;
    }
    for (i, insn) in am.insns.iter().enumerate() {
        if i == r_idx || !is_invoke(insn.opcode) {
            continue;
        }
        let i_blk = am.insn_to_block[i];
        let doms = if i_blk == r_blk {
            i < r_idx
        } else {
            am.cfg_analysis.dom.dominates(i_blk, r_blk)
        };
        if !doms {
            continue;
        }
        let Some((owner, name, desc)) = invoke_target(am.cv, insn) else {
            continue;
        };
        let Some(guard_op) = classify_atomic_guard_op(prog, &owner, &name, &desc) else {
            continue;
        };
        for (c, ci) in am.insns.iter().enumerate() {
            if !is_cond_branch(ci.opcode) || !am.consumed_producers[c].contains(&insn.bci) {
                continue;
            }
            let c_blk = am.insn_to_block[c];
            if c_blk == r_blk || !am.cfg_analysis.dom.dominates(c_blk, r_blk) {
                continue;
            }
            let Some(arm0) = (c + 1 < am.insns.len()).then_some(c + 1) else {
                continue;
            };
            let Some(arm1) = branch_target_bci(ci).and_then(|bci| am.bci_to_idx.get(&bci).copied())
            else {
                continue;
            };
            if arm0 == arm1 || arm0 == c || arm1 == c {
                continue;
            }
            let arm0_reaches = cfg_reachable_between(am, arm0, r_idx, false, false, Some(c));
            let arm1_reaches = cfg_reachable_between(am, arm1, r_idx, false, false, Some(c));
            if !(arm0_reaches ^ arm1_reaches) {
                continue;
            }
            let is_direct_result = am.consumed_producers[c].iter().all(|&pb| {
                pb == insn.bci
                    || am.bci_to_idx.get(&pb).is_some_and(|&pi| {
                        local_load_slot(&am.insns[pi]).is_some()
                            || local_store_slot(&am.insns[pi]).is_some()
                    })
            });
            if !is_direct_result {
                continue;
            }
            let winner_controls = match guard_op {
                AtomicGuardOp::SuccessBool => match ci.opcode {
                    // `IFEQ` branches on 0 (`false` = fail), so fallthrough `arm0` is `true` (winner).
                    OP_IFEQ => arm0_reaches && !arm1_reaches,
                    // `IFNE` branches on non-zero (`true` = winner), so branch target `arm1` is winner.
                    OP_IFNE => arm1_reaches && !arm0_reaches,
                    _ => false,
                },
                AtomicGuardOp::PreviousValue => {
                    let arg_const = am.call_arg_consts.get(&i).and_then(|v| v.last().copied());
                    if desc.ends_with(")Z") {
                        match arg_const.and_then(|(ci_val, _)| ci_val) {
                            // `AtomicBoolean.getAndSet(true)` returns PREVIOUS value:
                            // `false` (0) means this thread flipped `false -> true` (winner).
                            Some(1) => match ci.opcode {
                                OP_IFNE => arm0_reaches && !arm1_reaches,
                                OP_IFEQ => arm1_reaches && !arm0_reaches,
                                _ => false,
                            },
                            // `AtomicBoolean.getAndSet(false)` wins when previous value was `true` (non-zero).
                            Some(0) => match ci.opcode {
                                OP_IFEQ => arm0_reaches && !arm1_reaches,
                                OP_IFNE => arm1_reaches && !arm0_reaches,
                                _ => false,
                            },
                            _ => false,
                        }
                    } else if desc.ends_with(")I") {
                        match arg_const.and_then(|(ci_val, _)| ci_val) {
                            // `AtomicInteger.getAndSet(k != 0)` wins when previous value was 0.
                            Some(nv) if nv != 0 => match ci.opcode {
                                OP_IFNE => arm0_reaches && !arm1_reaches,
                                OP_IFEQ => arm1_reaches && !arm0_reaches,
                                _ => false,
                            },
                            // `AtomicInteger.getAndSet(0)` wins when previous value was non-zero.
                            Some(0) => match ci.opcode {
                                OP_IFEQ => arm0_reaches && !arm1_reaches,
                                OP_IFNE => arm1_reaches && !arm0_reaches,
                                _ => false,
                            },
                            _ => false,
                        }
                    } else if desc.ends_with(';') {
                        match arg_const.and_then(|(_, is_null)| is_null) {
                            // `AtomicReference.getAndSet(null)` wins when previous value was non-null.
                            Some(true) => match ci.opcode {
                                OP_IFNULL => arm0_reaches && !arm1_reaches,
                                OP_IFNONNULL => arm1_reaches && !arm0_reaches,
                                _ => false,
                            },
                            // `AtomicReference.getAndSet(nonNull)` wins when previous value was null.
                            Some(false) => match ci.opcode {
                                OP_IFNONNULL => arm0_reaches && !arm1_reaches,
                                OP_IFNULL => arm1_reaches && !arm0_reaches,
                                _ => false,
                            },
                            None => false,
                        }
                    } else {
                        false
                    }
                }
            };
            if winner_controls {
                return true;
            }
        }
    }
    false
}

fn make_finding(
    am: &AnalyzedMethod<'_>,
    kind: ConcurrencyBugKind,
    severity: &str,
    bci: u32,
    field_or_lock: String,
    description: String,
    remediation: String,
    witness_chain: Vec<String>,
) -> ConcurrencyFinding {
    ConcurrencyFinding {
        kind,
        severity: severity.to_string(),
        class_name: s(&am.cv.this_class).replace('/', "."),
        method_name: s(&am.method.name).to_string(),
        descriptor: s(&am.method.descriptor).to_string(),
        source_file: am.cv.source_file.as_deref().map(str::to_string),
        line: am.code.line_for_bci(bci),
        bci,
        field_or_lock,
        description,
        remediation,
        witness_chain,
    }
}

// ---------------------------------------------------------------------------
// Detector 1: Missing-volatile spin loop
// ---------------------------------------------------------------------------

struct SummaryLookup {
    effectively_final_fields: BTreeSet<(String, String, String)>,
    method_flags: BTreeMap<(String, String, String), u16>,
}

impl SummaryLookup {
    fn from_summary(summary: &super::cha_summary::ClasspathSummary) -> Self {
        let effectively_final_fields = summary
            .effectively_final_fields
            .iter()
            .map(|f| (f.owner.clone(), f.name.clone(), f.descriptor.clone()))
            .collect();
        let method_flags = summary
            .methods
            .iter()
            .map(|m| {
                (
                    (
                        m.class_name.clone(),
                        m.method_name.clone(),
                        m.descriptor.clone(),
                    ),
                    m.flags,
                )
            })
            .collect();
        Self {
            effectively_final_fields,
            method_flags,
        }
    }
}

fn detect_missing_volatile_spin_loops(
    am: &AnalyzedMethod<'_>,
    prog: &ProgramIndex<'_>,
    summary_lookup: Option<&SummaryLookup>,
    out: &mut Vec<ConcurrencyFinding>,
) {
    let mname = s(&am.method.name);
    if mname == "<clinit>" || (am.method.access_flags & ACC_SYNCHRONIZED) != 0 {
        return;
    }

    let mut reported_fields = HashSet::new();
    for (br_idx, insn) in am.insns.iter().enumerate() {
        let op = insn.opcode;
        if !(is_cond_branch(op) || is_uncond_branch(op)) {
            continue;
        }
        let Some(target_bci) = branch_target_bci(insn) else {
            continue;
        };
        if target_bci > insn.bci {
            continue;
        }
        let Some(&t_idx) = am.bci_to_idx.get(&target_bci) else {
            continue;
        };

        // Check safety barriers and non-spin loop-progression indicators across loop range t_idx..=br_idx.
        let mut has_barrier = false;
        let mut written_fields_in_loop: HashSet<(String, String, String)> = HashSet::new();
        let mut has_loop_progression = false;
        let mut stored_locals_in_loop: HashSet<u16> = HashSet::new();
        for idx in t_idx..=br_idx {
            let l_insn = &am.insns[idx];
            if am.min_lock_depth[idx] > 0
                || l_insn.opcode == OP_MONITORENTER
                || l_insn.opcode == OP_MONITOREXIT
            {
                has_barrier = true;
                break;
            }
            // Induction increments (IINC) or array writes (*ASTORE) indicate a traversal/computation loop,
            // not a busy-wait spin loop waiting on another thread.
            if l_insn.opcode == 0x84 || matches!(l_insn.opcode, 0x4F..=0x56) {
                has_loop_progression = true;
            }
            if let Some(slot) = local_store_slot(l_insn) {
                stored_locals_in_loop.insert(slot);
            }
            if matches!(
                l_insn.opcode,
                OP_GETFIELD | OP_GETSTATIC | OP_PUTFIELD | OP_PUTSTATIC
            ) {
                if let Some((owner, name, desc)) = field_ref_target(am.cv, l_insn) {
                    if matches!(l_insn.opcode, OP_PUTFIELD | OP_PUTSTATIC) {
                        written_fields_in_loop.insert((owner.clone(), name.clone(), desc.clone()));
                    }
                    if let Some((_, flags)) = prog.resolve_field_flags(&owner, &name, &desc) {
                        if (flags & ACC_VOLATILE) != 0 {
                            has_barrier = true;
                            break;
                        }
                    }
                }
            }
            if is_invoke(l_insn.opcode) {
                if let Some((owner, cname, cdesc)) = invoke_target(am.cv, l_insn) {
                    if prog.is_lock_acquire(&owner, &cname)
                        || prog.is_lock_release(&owner, &cname)
                    {
                        has_barrier = true;
                        break;
                    }
                    match classify_spin_sync_call(&owner, &cname) {
                        SpinSyncKind::Barrier => {
                            has_barrier = true;
                            break;
                        }
                        SpinSyncKind::PlainOrNonBarrier => {}
                        SpinSyncKind::Other => {
                            let is_spin_hint = (owner == "java/lang/Thread"
                                && matches!(cname.as_str(), "yield" | "onSpinWait" | "sleep"))
                                || (owner == "java/util/concurrent/locks/LockSupport"
                                    && matches!(cname.as_str(), "parkNanos" | "parkUntil"));
                            let is_pure_summary_helper = summary_lookup
                                .and_then(|sl| sl.method_flags.get(&(owner, cname, cdesc)))
                                .is_some_and(|&flags| {
                                    (flags
                                        & (super::cha_summary::FLAG_HAS_SYNC
                                            | super::cha_summary::FLAG_WRITES_SHARED
                                            | super::cha_summary::FLAG_HAS_ENV_OR_CLOCK))
                                        == 0
                                });
                            if !is_spin_hint && !is_pure_summary_helper {
                                has_loop_progression = true;
                            }
                        }
                    }
                }
            }
        }
        if has_barrier || has_loop_progression {
            continue;
        }

        // Find conditional branches that control loop exit/repeat and consume a loop-invariant
        // non-volatile, non-final field read.
        for c_idx in t_idx..=br_idx {
            if !is_cond_branch(am.insns[c_idx].opcode) {
                continue;
            }
            let c_target = branch_target_bci(&am.insns[c_idx]);
            let controls_loop = c_idx == br_idx
                || c_target.is_some_and(|tb| tb > insn.bci || tb < target_bci);
            if !controls_loop {
                continue;
            }
            for &prod_bci in &am.consumed_producers[c_idx] {
                let Some(&p_idx) = am.bci_to_idx.get(&prod_bci) else {
                    continue;
                };
                if p_idx < t_idx || p_idx > br_idx {
                    continue;
                }
                let p_insn = &am.insns[p_idx];
                if p_insn.opcode != OP_GETFIELD && p_insn.opcode != OP_GETSTATIC {
                    continue;
                }
                if p_insn.opcode == OP_GETFIELD {
                    // Reject linked-list/cursor traversals where the receiver local changes inside the loop.
                    let receiver_mutated = am.consumed_producers[p_idx].iter().any(|&rbci| {
                        am.bci_to_idx
                            .get(&rbci)
                            .and_then(|&ridx| local_load_slot(&am.insns[ridx]))
                            .is_some_and(|(slot, _)| stored_locals_in_loop.contains(&slot))
                    });
                    if receiver_mutated {
                        continue;
                    }
                }
                let Some((owner, fname, fdesc)) = field_ref_target(am.cv, p_insn) else {
                    continue;
                };
                if written_fields_in_loop.contains(&(owner.clone(), fname.clone(), fdesc.clone())) {
                    continue;
                }
                let resolved = prog.resolve_field_flags(&owner, &fname, &fdesc);
                let decl_owner = resolved
                    .as_ref()
                    .map(|(decl, _)| decl.clone())
                    .unwrap_or_else(|| owner.clone());
                if summary_lookup.is_some_and(|sl| {
                    sl.effectively_final_fields.contains(&(
                        owner.clone(),
                        fname.clone(),
                        fdesc.clone(),
                    )) || sl.effectively_final_fields.contains(&(
                        decl_owner,
                        fname.clone(),
                        fdesc.clone(),
                    ))
                }) {
                    continue;
                }
                if let Some((_, flags)) = resolved {
                    if (flags & ACC_VOLATILE) != 0 || (flags & ACC_FINAL) != 0 {
                        continue;
                    }
                } else if !prog.is_field_written_outside_init(&owner, &fname, &fdesc) {
                    continue;
                }

                if reported_fields.insert((owner.clone(), fname.clone(), fdesc.clone())) {
                    let fq = format!("{}.{}:{}", owner.replace('/', "."), fname, fdesc);
                    out.push(make_finding(
                        am,
                        ConcurrencyBugKind::MissingVolatileSpinLoop,
                        "high",
                        p_insn.bci,
                        fq.clone(),
                        format!(
                            "Busy-wait spin loop [{target_bci}..{}] polls non-volatile field {fq} without synchronization or memory fence",
                            insn.bci
                        ),
                        format!(
                            "Declare field `{fname}` as `volatile` or guard the loop condition with a lock / Atomic*."
                        ),
                        vec![
                            format!("loop_head@{target_bci}"),
                            format!("field_read@{}:{owner}.{fname}", p_insn.bci),
                            format!("branch_cond@{}", am.insns[c_idx].bci),
                            format!("back_edge@{}", insn.bci),
                        ],
                    ));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Detector 2: Broken Double-Checked Locking
// ---------------------------------------------------------------------------

/// Given a conditional branch `c_idx` (testing a reference via `IFNULL`/`IFNONNULL` or a boolean
/// flag via `IFEQ`/`IFNE`), returns `(uninit_arm_idx, init_arm_idx)` — the entry instruction
/// indices of the uninitialized (`null`/`false`) and initialized (`non-null`/`true`) arms.
fn dcl_branch_arms(
    am: &AnalyzedMethod<'_>,
    c_idx: usize,
    is_bool: bool,
) -> Option<(usize, usize)> {
    let c_insn = &am.insns[c_idx];
    let target_bci = branch_target_bci(c_insn)?;
    let target_idx = *am.bci_to_idx.get(&target_bci)?;
    let fallthrough_idx = (c_idx + 1 < am.insns.len()).then_some(c_idx + 1)?;
    match (is_bool, c_insn.opcode) {
        (false, OP_IFNONNULL) | (true, OP_IFNE) => Some((fallthrough_idx, target_idx)),
        (false, OP_IFNULL) | (true, OP_IFEQ) => Some((target_idx, fallthrough_idx)),
        _ => None,
    }
}

fn detect_broken_dcl(
    am: &AnalyzedMethod<'_>,
    prog: &ProgramIndex<'_>,
    dcl_reported: &mut HashSet<(String, String, String, String, String, String)>,
    out: &mut Vec<ConcurrencyFinding>,
) {
    if am
        .method
        .annotations
        .iter()
        .any(|a| a.descriptor.ends_with("GuardedBy;"))
    {
        return;
    }
    let cls = s(&am.cv.this_class).to_string();
    let mname = s(&am.method.name).to_string();
    let mdesc = s(&am.method.descriptor).to_string();

    for (r1_idx, r1_insn) in am.insns.iter().enumerate() {
        if r1_insn.opcode != OP_GETFIELD && r1_insn.opcode != OP_GETSTATIC {
            continue;
        }
        if am.min_lock_depth[r1_idx] > 0 {
            continue;
        }
        let Some((owner, fname, fdesc)) = field_ref_target(am.cv, r1_insn) else {
            continue;
        };
        let is_bool = fdesc == "Z";
        if !fdesc.starts_with('L') && !fdesc.starts_with('[') && !is_bool {
            continue;
        }
        let Some((_, flags)) = prog.resolve_field_flags(&owner, &fname, &fdesc) else {
            continue;
        };
        if (flags & ACC_VOLATILE) != 0 || (flags & ACC_FINAL) != 0 {
            continue;
        }
        let key = (
            cls.clone(),
            mname.clone(),
            mdesc.clone(),
            owner.clone(),
            fname.clone(),
            fdesc.clone(),
        );
        if dcl_reported.contains(&key) {
            continue;
        }

        // Collect all candidate c1, r2, c2, w for this field using CFG reachability rather than
        // raw instruction-index order (so outlined slow paths at lower BCIs work too).
        let mut hit = None;
        'dcl: for (c1_idx, _) in am.insns.iter().enumerate() {
            if am.min_lock_depth[c1_idx] > 0
                || !am.consumed_producers[c1_idx].contains(&r1_insn.bci)
            {
                continue;
            }
            let Some((c1_uninit_idx, _)) = dcl_branch_arms(am, c1_idx, is_bool) else {
                continue;
            };
            if !cfg_reachable_between(am, r1_idx, c1_idx, true, false, None) {
                continue;
            }

            for acq in &am.lock_acquires {
                let Some(&l_idx) = am.bci_to_idx.get(&acq.bci) else {
                    continue;
                };
                if !cfg_reachable_between(am, c1_uninit_idx, l_idx, false, false, None) {
                    continue;
                }

                for (r2_idx, r2_insn) in am.insns.iter().enumerate() {
                    if am.min_lock_depth[r2_idx] == 0
                        || (r2_insn.opcode != OP_GETFIELD && r2_insn.opcode != OP_GETSTATIC)
                    {
                        continue;
                    }
                    if !field_ref_target(am.cv, r2_insn)
                        .is_some_and(|(o, n, d)| o == owner && n == fname && d == fdesc)
                    {
                        continue;
                    }
                    if !cfg_reachable_between(am, l_idx, r2_idx, false, false, None) {
                        continue;
                    }

                    for (c2_idx, _) in am.insns.iter().enumerate() {
                        if am.min_lock_depth[c2_idx] == 0
                            || !am.consumed_producers[c2_idx].contains(&r2_insn.bci)
                        {
                            continue;
                        }
                        let Some((c2_uninit_idx, c2_init_idx)) =
                            dcl_branch_arms(am, c2_idx, is_bool)
                        else {
                            continue;
                        };
                        if !cfg_reachable_between(am, r2_idx, c2_idx, false, true, None) {
                            continue;
                        }

                        for (w_idx, w_insn) in am.insns.iter().enumerate() {
                            if am.min_lock_depth[w_idx] == 0
                                || (w_insn.opcode != OP_PUTFIELD && w_insn.opcode != OP_PUTSTATIC)
                            {
                                continue;
                            }
                            if !field_ref_target(am.cv, w_insn)
                                .is_some_and(|(o, n, d)| o == owner && n == fname && d == fdesc)
                            {
                                continue;
                            }
                            if cfg_reachable_between(am, c2_uninit_idx, w_idx, false, true, None)
                                && c2_init_idx != w_idx
                                && (is_return_or_throw(am.insns[c2_init_idx].opcode)
                                    || can_exit_avoiding(am, c2_init_idx, w_idx))
                            {
                                hit = Some((c1_idx, acq, r2_idx, w_idx));
                                break 'dcl;
                            }
                        }
                    }
                }
            }
        }

        let Some((c1_idx, acq, r2_idx, w_idx)) = hit else {
            continue;
        };
        if dcl_reported.insert(key) {
            let (c1_insn, r2_insn, w_insn) =
                (&am.insns[c1_idx], &am.insns[r2_idx], &am.insns[w_idx]);
            let fq = format!("{}.{}:{}", owner.replace('/', "."), fname, fdesc);
            out.push(make_finding(
                am,
                ConcurrencyBugKind::BrokenDoubleCheckedLocking,
                "high",
                r1_insn.bci,
                fq.clone(),
                format!(
                    "Broken double-checked locking on non-volatile reference field {fq}: unsafe publication allows observing partially constructed object"
                ),
                format!(
                    "Declare field `{fname}` as `volatile` (or use initialization-on-demand holder idiom)."
                ),
                vec![
                    format!("unlocked_read@{}:{owner}.{fname}", r1_insn.bci),
                    format!("null_check@{}", c1_insn.bci),
                    format!("lock_acquire@{}:{}", acq.bci, acq.lock.display_label()),
                    format!("locked_read@{}:{owner}.{fname}", r2_insn.bci),
                    format!("locked_write@{}:{owner}.{fname}", w_insn.bci),
                ],
            ));
        }
    }
}

// ---------------------------------------------------------------------------
// Detector 4: Non-Atomic volatile RMW
// ---------------------------------------------------------------------------

fn receivers_provably_distinct(
    am: &AnalyzedMethod<'_>,
    r_orig: Option<&ValOrigin>,
    w_orig: Option<&ValOrigin>,
    r_prods: Option<&BTreeSet<u32>>,
    w_prods: Option<&BTreeSet<u32>>,
) -> bool {
    let has_new = |prods: Option<&BTreeSet<u32>>| {
        prods.is_some_and(|ps| {
            ps.iter().any(|&bci| {
                am.bci_to_idx
                    .get(&bci)
                    .is_some_and(|&pi| am.insns[pi].opcode == OP_NEW)
            })
        })
    };
    if has_new(w_prods) || has_new(r_prods) {
        return true;
    }
    match (r_orig, w_orig) {
        (Some(ValOrigin::This(c1)), Some(ValOrigin::This(c2))) => c1 != c2,
        (Some(ValOrigin::Param(_, i)), Some(ValOrigin::Param(_, j))) => i != j,
        (Some(ValOrigin::Field(o1, f1, d1)), Some(ValOrigin::Field(o2, f2, d2))) => {
            (o1, f1, d1) != (o2, f2, d2)
        }
        (Some(ValOrigin::ClassObj(c1)), Some(ValOrigin::ClassObj(c2))) => c1 != c2,
        (Some(ValOrigin::This(_)), Some(ValOrigin::Param(..)))
        | (Some(ValOrigin::Param(..)), Some(ValOrigin::This(_)))
        | (Some(ValOrigin::This(_)), Some(ValOrigin::Field(..)))
        | (Some(ValOrigin::Field(..)), Some(ValOrigin::This(_)))
        | (Some(ValOrigin::Param(..)), Some(ValOrigin::Field(..)))
        | (Some(ValOrigin::Field(..)), Some(ValOrigin::Param(..))) => true,
        (Some(ValOrigin::Other), Some(ValOrigin::Other)) => match (r_prods, w_prods) {
            (Some(rp), Some(wp)) if !rp.is_empty() && !wp.is_empty() => rp.is_disjoint(wp),
            _ => false,
        },
        _ => false,
    }
}

fn is_varhandle_read(owner: &str, name: &str) -> bool {
    owner == "java/lang/invoke/VarHandle"
        && matches!(name, "get" | "getVolatile" | "getAcquire" | "getOpaque")
}

fn is_varhandle_write(owner: &str, name: &str) -> bool {
    owner == "java/lang/invoke/VarHandle"
        && matches!(name, "set" | "setVolatile" | "setRelease" | "setOpaque")
}

fn same_varhandle_origin(
    r_orig: Option<&ValOrigin>,
    w_orig: Option<&ValOrigin>,
    r_prods: Option<&BTreeSet<u32>>,
    w_prods: Option<&BTreeSet<u32>>,
) -> bool {
    match (r_orig, w_orig) {
        (Some(ValOrigin::Field(o1, f1, d1)), Some(ValOrigin::Field(o2, f2, d2))) => {
            o1 == o2 && f1 == f2 && d1 == d2
        }
        (Some(ValOrigin::Param(_, i)), Some(ValOrigin::Param(_, j))) => i == j,
        (Some(ValOrigin::This(c1)), Some(ValOrigin::This(c2))) => c1 == c2,
        (Some(ValOrigin::Other), Some(ValOrigin::Other)) => match (r_prods, w_prods) {
            (Some(rp), Some(wp)) if !rp.is_empty() && !wp.is_empty() => !rp.is_disjoint(wp),
            _ => false,
        },
        _ => false,
    }
}

fn detect_non_atomic_volatile_rmw(
    am: &AnalyzedMethod<'_>,
    prog: &ProgramIndex<'_>,
    rmw_reported: &mut HashSet<(String, String, String, String, String, String)>,
    out: &mut Vec<ConcurrencyFinding>,
) {
    let mname = s(&am.method.name);
    if mname == "<init>"
        || mname == "<clinit>"
        || (am.method.access_flags & (ACC_SYNCHRONIZED | ACC_STATIC))
            == (ACC_SYNCHRONIZED | ACC_STATIC)
    {
        return;
    }
    // Synthetic `access$NNN` accessors (pre-nestmate inner-class access) perform the update on
    // behalf of their callers, which hold whatever lock applies; the accessor is not the site.
    if (am.method.access_flags & ACC_SYNTHETIC) != 0 && mname.starts_with("access$") {
        return;
    }
    if let Some(super_cls) = am.cv.super_class.as_deref() {
        if super_cls.starts_with("com/google/protobuf/GeneratedMessage")
            || super_cls.starts_with("com/google/protobuf/AbstractMessage")
        {
            return;
        }
    }
    let simple_cls = am
        .cv
        .this_class
        .rsplit('/')
        .next()
        .unwrap_or(&am.cv.this_class);
    if simple_cls.ends_with("Builder")
        || simple_cls.ends_with("Iterator")
        || simple_cls.ends_with("FileVisitor")
    {
        return;
    }
    if am
        .method
        .annotations
        .iter()
        .any(|a| a.descriptor.ends_with("GuardedBy;"))
    {
        return;
    }
    let cls = s(&am.cv.this_class).to_string();
    let mdesc = s(&am.method.descriptor).to_string();

    for (w_idx, w_insn) in am.insns.iter().enumerate() {
        if w_insn.opcode != OP_PUTFIELD && w_insn.opcode != OP_PUTSTATIC {
            continue;
        }
        let locked = if w_insn.opcode == OP_PUTSTATIC {
            am.min_static_lock_depth[w_idx] > 0
        } else {
            am.min_lock_depth[w_idx] > 0
        };
        if locked {
            continue;
        }
        let Some((owner, fname, fdesc)) = field_ref_target(am.cv, w_insn) else {
            continue;
        };
        let Some((_, flags)) = prog.resolve_field_flags(&owner, &fname, &fdesc) else {
            continue;
        };
        if (flags & ACC_VOLATILE) == 0 {
            continue;
        }

        // First operand pushed to PUTFIELD/PUTSTATIC value is operand_origins[w_idx][0].
        let is_arith_of_same_field = am.operand_origins[w_idx]
            .first()
            .map(|orig| {
                matches!(orig, ValOrigin::ArithOfField(o, n, d) if o == &owner && n == &fname && d == &fdesc)
            })
            .unwrap_or(false);

        if !is_arith_of_same_field {
            let has_arith_prod = am.consumed_producers[w_idx].iter().any(|&p_bci| {
                am.bci_to_idx
                    .get(&p_bci)
                    .map(|&p_idx| {
                        let op = am.insns[p_idx].opcode;
                        is_arith_or_bit_op(op) || op == OP_IINC
                    })
                    .unwrap_or(false)
            });
            if !has_arith_prod {
                continue;
            }
        }

        let w_recv_orig = am.operand_origins[w_idx].get(1);
        let w_recv_prods = am.receiver_producers.get(&w_idx);
        let Some(read_bci) = am.consumed_producers[w_idx].iter().copied().find(|&p_bci| {
            let Some(&p_idx) = am.bci_to_idx.get(&p_bci) else {
                return false;
            };
            let r_insn = &am.insns[p_idx];
            let same_field = (r_insn.opcode == OP_GETFIELD || r_insn.opcode == OP_GETSTATIC)
                && field_ref_target(am.cv, r_insn)
                    .map(|(o, n, d)| o == owner && n == fname && d == fdesc)
                    .unwrap_or(false);
            if !same_field {
                return false;
            }
            if w_insn.opcode == OP_PUTFIELD && r_insn.opcode == OP_GETFIELD {
                let r_recv_orig = am.operand_origins[p_idx].first();
                let r_recv_prods = am.receiver_producers.get(&p_idx);
                if receivers_provably_distinct(
                    am,
                    r_recv_orig,
                    w_recv_orig,
                    r_recv_prods,
                    w_recv_prods,
                ) {
                    return false;
                }
            }
            true
        }) else {
            continue;
        };

        let key = (
            cls.clone(),
            mname.to_string(),
            mdesc.clone(),
            owner.clone(),
            fname.clone(),
            fdesc.clone(),
        );
        if rmw_reported.insert(key) {
            let fq = format!("{}.{}:{}", owner.replace('/', "."), fname, fdesc);
            out.push(make_finding(
                am,
                ConcurrencyBugKind::NonAtomicVolatileRmw,
                "high",
                w_insn.bci,
                fq.clone(),
                format!(
                    "Non-atomic compound read-modify-write on volatile field {fq}: lost updates under concurrent execution"
                ),
                format!(
                    "Replace volatile field `{fname}` with `AtomicInteger`/`AtomicLong`/`LongAdder` or synchronize the compound update."
                ),
                vec![
                    format!("volatile_read@{read_bci}:{owner}.{fname}"),
                    format!("volatile_write@{}:{owner}.{fname}", w_insn.bci),
                ],
            ));
        }
    }

    // VarHandle non-atomic RMW: get/getVolatile/getAcquire/getOpaque feeding
    // set/setVolatile/setRelease/setOpaque on the same VarHandle and compatible target object.
    let mut vh_reads: Vec<(usize, Option<ValOrigin>, Option<&BTreeSet<u32>>, &[(ValOrigin, BTreeSet<u32>)], String)> =
        Vec::new();
    for (r_idx, r_insn) in am.insns.iter().enumerate() {
        if !is_invoke(r_insn.opcode) || am.min_static_lock_depth[r_idx] > 0 {
            continue;
        }
        let Some((owner, name, _)) = invoke_target(am.cv, r_insn) else {
            continue;
        };
        if !is_varhandle_read(&owner, &name) {
            continue;
        }
        let r_args = am.call_args.get(&r_idx).map(Vec::as_slice).unwrap_or(&[]);
        if !r_args.is_empty() && am.min_lock_depth[r_idx] > 0 {
            continue;
        }
        vh_reads.push((
            r_idx,
            am.operand_origins[r_idx].first().cloned(),
            am.receiver_producers.get(&r_idx),
            r_args,
            name,
        ));
    }
    if vh_reads.is_empty() {
        return;
    }

    for (w_idx, w_insn) in am.insns.iter().enumerate() {
        if !is_invoke(w_insn.opcode) || am.min_static_lock_depth[w_idx] > 0 {
            continue;
        }
        let Some((w_owner, w_name, _)) = invoke_target(am.cv, w_insn) else {
            continue;
        };
        if !is_varhandle_write(&w_owner, &w_name) {
            continue;
        }
        let Some(w_args) = am.call_args.get(&w_idx) else {
            continue;
        };
        let Some(new_val) = w_args.last() else {
            continue;
        };
        let w_vh_orig = am.operand_origins[w_idx].first();
        let w_vh_prods = am.receiver_producers.get(&w_idx);

        for (r_idx, r_vh_orig, r_vh_prods, r_args, r_name) in &vh_reads {
            if *r_idx == w_idx || w_args.len() != r_args.len() + 1 {
                continue;
            }
            let is_static_vh = r_args.is_empty();
            if !is_static_vh && am.min_lock_depth[w_idx] > 0 {
                continue;
            }
            if !same_varhandle_origin(r_vh_orig.as_ref(), w_vh_orig, *r_vh_prods, w_vh_prods) {
                continue;
            }
            let targets_compatible = r_args.iter().zip(&w_args[..r_args.len()]).all(|(ra, wa)| {
                !receivers_provably_distinct(
                    am,
                    Some(&ra.0),
                    Some(&wa.0),
                    Some(&ra.1),
                    Some(&wa.1),
                )
            });
            if !targets_compatible {
                continue;
            }
            let r_bci = am.insns[*r_idx].bci;
            if !producers_depend_on(am, &new_val.1, r_bci) {
                continue;
            }
            if !cfg_reachable_between_scoped(am, *r_idx, w_idx, true, false, None, is_static_vh)
                || cas_guard_dominates(am, prog, *r_idx)
            {
                continue;
            }

            let (vh_owner, vh_field, vh_desc, label) = match w_vh_orig {
                Some(ValOrigin::Field(o, f, d)) => (
                    o.clone(),
                    f.clone(),
                    d.clone(),
                    format!("{}.{}", o.replace('/', "."), f),
                ),
                _ => (
                    format!("VarHandle@{r_bci}"),
                    w_name.clone(),
                    String::new(),
                    format!("VarHandle@{r_bci}:{w_name}"),
                ),
            };
            let key = (
                cls.clone(),
                mname.to_string(),
                mdesc.clone(),
                vh_owner,
                vh_field,
                vh_desc,
            );
            if rmw_reported.insert(key) {
                out.push(make_finding(
                    am,
                    ConcurrencyBugKind::NonAtomicVolatileRmw,
                    "high",
                    w_insn.bci,
                    label.clone(),
                    format!(
                        "Non-atomic compound read-modify-write via VarHandle `{r_name}` -> `{w_name}` on {label}: lost updates under concurrent execution"
                    ),
                    format!(
                        "Use `VarHandle.getAndAdd` / `compareAndSet` loop instead of `{r_name}` followed by `{w_name}`."
                    ),
                    vec![
                        format!("varhandle_read@{r_bci}:{r_name}"),
                        format!("varhandle_write@{}:{w_name}", w_insn.bci),
                    ],
                ));
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Detector 3: Unsynchronized Check-Then-Act
// ---------------------------------------------------------------------------

/// Program-wide facts the check-then-act detector needs as evidence of concurrent use.
struct CtaEvidence {
    /// `(canonical nest host, declaring class, field, descriptor)` read or written somewhere in
    /// the nest while a lock is held (outside constructors / static initializers).
    locked_field_access: HashSet<(String, String, String, String)>,
}

impl CtaEvidence {
    fn collect(methods: &[AnalyzedMethod<'_>], prog: &ProgramIndex<'_>) -> Self {
        let mut locked_field_access = HashSet::new();
        for am in methods {
            let mname = s(&am.method.name);
            if mname == "<init>" || mname == "<clinit>" {
                continue;
            }
            let nest_host = canonical_nest_host(am.cv);
            for (idx, insn) in am.insns.iter().enumerate() {
                if am.min_lock_depth[idx] == 0
                    || !matches!(insn.opcode, OP_GETFIELD | OP_PUTFIELD | OP_GETSTATIC | OP_PUTSTATIC)
                {
                    continue;
                }
                if let Some((owner, name, desc)) = field_ref_target(am.cv, insn) {
                    let decl = prog
                        .resolve_field_flags(&owner, &name, &desc)
                        .map(|(d, _)| d)
                        .unwrap_or(owner);
                    locked_field_access.insert((nest_host.to_string(), decl, name, desc));
                }
            }
        }
        Self { locked_field_access }
    }
}

fn detect_unsynchronized_cta(
    am: &AnalyzedMethod<'_>,
    prog: &ProgramIndex<'_>,
    ev: &CtaEvidence,
    dcl_reported: &HashSet<(String, String, String, String, String, String)>,
    rmw_reported: &HashSet<(String, String, String, String, String, String)>,
    out: &mut Vec<ConcurrencyFinding>,
) {
    let mname = s(&am.method.name);
    if mname == "<init>"
        || mname == "<clinit>"
        || (am.method.access_flags & (ACC_SYNCHRONIZED | ACC_STATIC))
            == (ACC_SYNCHRONIZED | ACC_STATIC)
    {
        return;
    }
    if let Some(super_cls) = am.cv.super_class.as_deref() {
        if super_cls.starts_with("com/google/protobuf/GeneratedMessage")
            || super_cls.starts_with("com/google/protobuf/AbstractMessage")
        {
            return;
        }
    }
    let simple_cls = am
        .cv
        .this_class
        .rsplit('/')
        .next()
        .unwrap_or(&am.cv.this_class);
    if simple_cls.ends_with("Builder")
        || simple_cls.ends_with("Iterator")
        || simple_cls.ends_with("FileVisitor")
    {
        return;
    }
    if am
        .method
        .annotations
        .iter()
        .any(|a| a.descriptor.ends_with("GuardedBy;"))
    {
        return;
    }
    let cls = s(&am.cv.this_class).to_string();
    let mdesc = s(&am.method.descriptor).to_string();

    // Index the unlocked candidate instructions once instead of rescanning the method per read.
    let mut branches: Vec<usize> = Vec::new();
    let mut field_writes: HashMap<(String, String, String), Vec<usize>> = HashMap::new();
    let mut coll_writes: HashMap<(String, String, String), Vec<(usize, String, String)>> =
        HashMap::new();
    for (idx, insn) in am.insns.iter().enumerate() {
        let op = insn.opcode;
        if is_cond_branch(op) {
            if am.min_static_lock_depth[idx] == 0 {
                branches.push(idx);
            }
        } else if op == OP_PUTFIELD {
            if am.min_lock_depth[idx] == 0 {
                if let Some((o, n, d)) = field_ref_target(am.cv, insn) {
                    field_writes.entry((o, n, d)).or_default().push(idx);
                }
            }
        } else if op == OP_PUTSTATIC {
            if am.min_static_lock_depth[idx] == 0 {
                if let Some((o, n, d)) = field_ref_target(am.cv, insn) {
                    field_writes.entry((o, n, d)).or_default().push(idx);
                }
            }
        } else if is_invoke(op) && am.min_static_lock_depth[idx] == 0 {
            let Some((o, m, d)) = invoke_target(am.cv, insn) else {
                continue;
            };
            if !is_collection_cta_write(&o, &m, &d) {
                continue;
            }
            if let Some(ValOrigin::Field(fo, fnm, fdesc)) = am.operand_origins[idx].first() {
                let is_static_coll = prog
                    .resolve_field_flags(fo, fnm, fdesc)
                    .is_some_and(|(_, fl)| (fl & ACC_STATIC) != 0);
                if is_static_coll || am.min_lock_depth[idx] == 0 {
                    coll_writes
                        .entry((fo.clone(), fnm.clone(), fdesc.clone()))
                        .or_default()
                        .push((idx, m, d));
                }
            }
        }
    }

    // (a) Field Check-Then-Act. Reported only with evidence of intended concurrent use:
    //   high   - the field is accessed with a lock held elsewhere in this class (inconsistent
    //            synchronization, SpotBugs IS2 style) or is annotated @GuardedBy;
    //   medium - a volatile primitive/boolean/enum state flag (`if (!started) started = true`).
    // Plain fields with no lock evidence (lazy-init caches, iterator cursors, confined state)
    // are not reported: nothing indicates they are shared.
    let mut reported_fields = HashSet::new();
    for (r_idx, r_insn) in am.insns.iter().enumerate() {
        if field_writes.is_empty() {
            break;
        }
        if r_insn.opcode != OP_GETFIELD && r_insn.opcode != OP_GETSTATIC {
            continue;
        }
        let is_static_op = r_insn.opcode == OP_GETSTATIC;
        let r_locked = if is_static_op {
            am.min_static_lock_depth[r_idx] > 0
        } else {
            am.min_lock_depth[r_idx] > 0
        };
        if r_locked {
            continue;
        }
        let Some((owner, fname, fdesc)) = field_ref_target(am.cv, r_insn) else {
            continue;
        };
        let fkey = (owner.clone(), fname.clone(), fdesc.clone());
        let Some(writes) = field_writes.get(&fkey) else {
            continue;
        };
        if reported_fields.contains(&fkey) {
            continue;
        }
        let Some((decl, flags)) = prog.resolve_field_flags(&owner, &fname, &fdesc) else {
            continue;
        };
        if (flags & ACC_FINAL) != 0 {
            continue;
        }
        let key = (
            cls.clone(),
            mname.to_string(),
            mdesc.clone(),
            owner.clone(),
            fname.clone(),
            fdesc.clone(),
        );
        if dcl_reported.contains(&key) || rmw_reported.contains(&key) {
            continue;
        }
        let nest_host = canonical_nest_host(am.cv).to_string();
        let lock_evidence = ev
            .locked_field_access
            .contains(&(nest_host, decl.clone(), fname.clone(), fdesc.clone()))
            || prog
                .guarded_by_fields
                .contains(&(decl.clone(), fname.clone(), fdesc.clone()));
        let volatile_flag = (flags & ACC_VOLATILE) != 0 && prog.is_state_flag_type(&fdesc);
        let severity = if lock_evidence {
            "high"
        } else if volatile_flag {
            "medium"
        } else {
            continue;
        };

        // A branch on the read must control the write: the write must not post-dominate the
        // branch (`if (x == 0) log(); x = 4;` is not check-then-act) unless the written value is
        // computed from the read.
        let mut hit = None;
        'search: for &c_idx in &branches {
            let c_locked = if is_static_op {
                am.min_static_lock_depth[c_idx] > 0
            } else {
                am.min_lock_depth[c_idx] > 0
            };
            if c_locked || c_idx <= r_idx || !am.consumed_producers[c_idx].contains(&r_insn.bci) {
                continue;
            }
            for &w_idx in writes {
                let w_static = am.insns[w_idx].opcode == OP_PUTSTATIC;
                if w_idx <= c_idx || (w_static && am.min_static_lock_depth[w_idx] > 0) || (!w_static && am.min_lock_depth[w_idx] > 0) {
                    continue;
                }
                if cfg_reachable_between_scoped(
                    am,
                    c_idx,
                    w_idx,
                    true,
                    false,
                    Some(r_idx),
                    is_static_op || w_static,
                ) && (can_exit_avoiding(am, c_idx, w_idx)
                    || value_depends_on(am, w_idx, r_insn.bci))
                {
                    hit = Some((c_idx, w_idx));
                    break 'search;
                }
            }
        }
        let Some((c_idx, w_idx)) = hit else {
            continue;
        };
        if cas_guard_dominates(am, prog, r_idx) {
            continue;
        }
        reported_fields.insert(fkey);
        let (c_insn, w_insn) = (&am.insns[c_idx], &am.insns[w_idx]);
        let fq = format!("{}.{}:{}", owner.replace('/', "."), fname, fdesc);
        let (description, remediation) = if lock_evidence {
            (
                format!(
                    "Unsynchronized check-then-act on field {fq}: state checked at bci {} can be invalidated before write at bci {}, while other accesses to `{fname}` in this class hold a lock (inconsistent synchronization)",
                    c_insn.bci, w_insn.bci
                ),
                format!(
                    "Hold the same lock that guards `{fname}` elsewhere across the check and the update, or use an atomic CAS."
                ),
            )
        } else {
            (
                format!(
                    "Non-atomic check-then-act on volatile state flag {fq}: two threads can both pass the check at bci {} before either writes at bci {}",
                    c_insn.bci, w_insn.bci
                ),
                format!(
                    "Replace `{fname}` with an `AtomicBoolean`/`AtomicReference` and `compareAndSet`, or guard the transition with a lock."
                ),
            )
        };
        out.push(make_finding(
            am,
            ConcurrencyBugKind::UnsynchronizedCheckThenAct,
            severity,
            r_insn.bci,
            fq,
            description,
            remediation,
            vec![
                format!("check_read@{}:{owner}.{fname}", r_insn.bci),
                format!("branch@{}", c_insn.bci),
                format!("act_write@{}:{owner}.{fname}", w_insn.bci),
            ],
        ));
    }

    // (b) Map/Collection Check-Then-Act, only on java.util.concurrent collections (declared or
    // constructed type): a compound op on a concurrent collection defeats its thread safety,
    // while HashMap/ArrayList fields carry no evidence of concurrent use.
    let mut reported_cols = HashSet::new();
    for (r_idx, r_insn) in am.insns.iter().enumerate() {
        if coll_writes.is_empty() {
            break;
        }
        if !is_invoke(r_insn.opcode) || am.min_static_lock_depth[r_idx] > 0 {
            continue;
        }
        let Some((c_owner, c_method, _)) = invoke_target(am.cv, r_insn) else {
            continue;
        };
        if !is_collection_cta_read(&c_owner, &c_method) {
            continue;
        }
        let Some(ValOrigin::Field(f_owner, f_name, f_desc)) =
            am.operand_origins[r_idx].first().cloned()
        else {
            continue;
        };
        let is_static_coll = prog
            .resolve_field_flags(&f_owner, &f_name, &f_desc)
            .is_some_and(|(_, fl)| (fl & ACC_STATIC) != 0);
        if !is_static_coll && am.min_lock_depth[r_idx] > 0 {
            continue;
        }
        let fkey = (f_owner.clone(), f_name.clone(), f_desc.clone());
        let Some(writes) = coll_writes.get(&fkey) else {
            continue;
        };
        if reported_cols.contains(&fkey)
            || !prog.is_concurrent_collection_field(&f_owner, &f_name, &f_desc)
        {
            continue;
        }

        // (b1) a branch on the check result controls the mutation.
        let mut hit: Option<(Option<usize>, usize, &str)> = None;
        'search: for &c_idx in &branches {
            let c_locked = if is_static_coll {
                am.min_static_lock_depth[c_idx] > 0
            } else {
                am.min_lock_depth[c_idx] > 0
            };
            if c_locked || c_idx <= r_idx || !am.consumed_producers[c_idx].contains(&r_insn.bci) {
                continue;
            }
            for (w_idx, w_method, _) in writes {
                if *w_idx <= c_idx {
                    continue;
                }
                if cfg_reachable_between_scoped(
                    am,
                    c_idx,
                    *w_idx,
                    true,
                    false,
                    Some(r_idx),
                    is_static_coll,
                ) && can_exit_avoiding(am, c_idx, *w_idx)
                {
                    hit = Some((Some(c_idx), *w_idx, w_method.as_str()));
                    break 'search;
                }
            }
        }
        // (b2) get-then-put: the value written back is computed from the value read.
        if hit.is_none() && c_method == "get" {
            hit = writes
                .iter()
                .find(|(w_idx, w_method, w_desc)| {
                    *w_idx > r_idx
                        && (w_method == "put"
                            || (w_method == "replace" && desc_param_count(w_desc) != 3))
                        && value_depends_on(am, *w_idx, r_insn.bci)
                        && cfg_reachable_between_scoped(
                            am,
                            r_idx,
                            *w_idx,
                            true,
                            false,
                            None,
                            is_static_coll,
                        )
                })
                .map(|(w_idx, w_method, _)| (None, *w_idx, w_method.as_str()));
        }
        let Some((c_idx, w_idx, w_method)) = hit else {
            continue;
        };
        reported_cols.insert(fkey);
        let w_insn = &am.insns[w_idx];
        let fq = format!("{}.{}", f_owner.replace('/', "."), f_name);
        let (description, remediation, middle) = match c_idx {
            Some(c) => (
                format!(
                    "Unsynchronized check-then-act on concurrent collection {fq}: `{c_method}` checked before `{w_method}` without holding a lock"
                ),
                format!(
                    "Use atomic operations (`putIfAbsent`, `computeIfAbsent`, `remove(key, value)`) or synchronize the check and mutation on `{f_name}`."
                ),
                format!("branch@{}", am.insns[c].bci),
            ),
            None => (
                format!(
                    "Non-atomic get-then-{w_method} on concurrent collection {fq}: the value read by `get` is written back by `{w_method}`, so concurrent updates are lost"
                ),
                format!("Use `merge`/`compute` (or a CAS loop with `replace(key, old, new)`) on `{f_name}`."),
                format!("value_flow@{}->{}", r_insn.bci, w_insn.bci),
            ),
        };
        out.push(make_finding(
            am,
            ConcurrencyBugKind::UnsynchronizedCheckThenAct,
            "high",
            r_insn.bci,
            fq,
            description,
            remediation,
            vec![
                format!("check_call@{}:{f_name}.{c_method}", r_insn.bci),
                middle,
                format!("act_call@{}:{f_name}.{w_method}", w_insn.bci),
            ],
        ));
    }
}

// ---------------------------------------------------------------------------
// Detector 5: Interprocedural Lock-Acquisition Order Graph (LAOG) Cycle
// ---------------------------------------------------------------------------

struct SymmetricSite {
    site_idx: usize,
    outer_idx: Option<usize>,
    self_ty: String,
    outer: LockId,
    inner: LockId,
    has_tie_lock: bool,
}

fn is_tiebreaker_branch(am: &AnalyzedMethod<'_>, c_idx: usize) -> bool {
    if !is_cond_branch(am.insns[c_idx].opcode) {
        return false;
    }
    let mut hash_call_bcis: HashSet<u32> = HashSet::new();
    let mut id_field_reads: Vec<(String, String, String, Option<&ValOrigin>, Option<&BTreeSet<u32>>)> =
        Vec::new();
    let mut int_getter_calls: Vec<(String, String, String, Option<&ValOrigin>, Option<&BTreeSet<u32>>)> =
        Vec::new();

    for &p_bci in &am.consumed_producers[c_idx] {
        let Some(&p_idx) = am.bci_to_idx.get(&p_bci) else {
            continue;
        };
        let p_insn = &am.insns[p_idx];
        if is_invoke(p_insn.opcode) {
            if let Some((owner, name, desc)) = invoke_target(am.cv, p_insn) {
                if (owner == "java/lang/Integer" && name == "compare")
                    || (owner == "java/lang/Long" && name == "compare")
                    || name == "compareTo"
                {
                    return true;
                }
                if (owner == "java/lang/System" && name == "identityHashCode")
                    || (owner == "java/util/Objects" && name == "hashCode")
                    || (name == "hashCode" && desc == "()I")
                {
                    hash_call_bcis.insert(p_bci);
                    if hash_call_bcis.len() >= 2 {
                        return true;
                    }
                }
                if p_insn.opcode != OP_INVOKESTATIC
                    && p_insn.opcode != OP_INVOKEDYNAMIC
                    && (desc == "()I" || desc == "()J")
                {
                    let recv_orig = am.operand_origins[p_idx].first();
                    let recv_prods = am.receiver_producers.get(&p_idx);
                    for (o2, n2, d2, ro2, rp2) in &int_getter_calls {
                        if o2 == &owner
                            && n2 == &name
                            && d2 == &desc
                            && receivers_provably_distinct(am, *ro2, recv_orig, *rp2, recv_prods)
                        {
                            return true;
                        }
                    }
                    int_getter_calls.push((owner, name, desc, recv_orig, recv_prods));
                }
            }
        } else if p_insn.opcode == OP_GETFIELD {
            if let Some((owner, name, desc)) = field_ref_target(am.cv, p_insn) {
                if desc == "I" || desc == "J" {
                    let recv_orig = am.operand_origins[p_idx].first();
                    let recv_prods = am.receiver_producers.get(&p_idx);
                    for (o2, n2, d2, ro2, rp2) in &id_field_reads {
                        if o2 == &owner
                            && n2 == &name
                            && d2 == &desc
                            && receivers_provably_distinct(am, *ro2, recv_orig, *rp2, recv_prods)
                        {
                            return true;
                        }
                    }
                    id_field_reads.push((owner, name, desc, recv_orig, recv_prods));
                }
            }
        }
    }
    false
}

fn collect_tiebreaker_branches(am: &AnalyzedMethod<'_>) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::new();
    for (c_idx, insn) in am.insns.iter().enumerate() {
        if !is_tiebreaker_branch(am, c_idx) {
            continue;
        }
        let Some(arm0) = (c_idx + 1 < am.insns.len()).then_some(c_idx + 1) else {
            continue;
        };
        let Some(arm1) = branch_target_bci(insn).and_then(|bci| am.bci_to_idx.get(&bci).copied())
        else {
            continue;
        };
        if arm0 != arm1 {
            out.push((c_idx, arm0, arm1));
        }
    }
    out
}

fn find_outer_acquire_idx(
    am: &AnalyzedMethod<'_>,
    outer: &LockId,
    site_idx: usize,
) -> Option<usize> {
    am.lock_acquires
        .iter()
        .filter(|oa| &oa.lock == outer)
        .filter_map(|oa| am.bci_to_idx.get(&oa.bci).copied())
        .find(|&oi| oi != site_idx && cfg_reachable_between(am, oi, site_idx, false, false, None))
}

fn tiebreaker_controls_site(
    am: &AnalyzedMethod<'_>,
    site: &SymmetricSite,
    all_sites: &[SymmetricSite],
    tie_branches: &[(usize, usize, usize)],
) -> bool {
    if tie_branches.is_empty() {
        return false;
    }
    let Some(outer_idx) = site.outer_idx else {
        // Outer lock came from ACC_SYNCHRONIZED at method entry before any branch in the body.
        return false;
    };

    for &(br_idx, arm0, arm1) in tie_branches {
        let arm0_reaches = cfg_reachable_between(am, arm0, site.site_idx, false, false, None);
        let arm1_reaches = cfg_reachable_between(am, arm1, site.site_idx, false, false, None);
        if arm0_reaches ^ arm1_reaches {
            let (arm_this, arm_other) = if arm0_reaches {
                (arm0, arm1)
            } else {
                (arm1, arm0)
            };
            if !cfg_reachable_between(am, arm_this, outer_idx, false, false, None) {
                continue;
            }
            let other_has_opposite_or_tie = all_sites.iter().any(|other| {
                other.self_ty == site.self_ty
                    && cfg_reachable_between(am, arm_other, other.site_idx, false, false, None)
                    && !cfg_reachable_between(am, arm_this, other.site_idx, false, false, None)
                    && ((other.outer == site.inner && other.inner == site.outer)
                        || other.has_tie_lock)
            });
            if other_has_opposite_or_tie {
                return true;
            }
        }

        // Ternary/local selection: branch dominates site and both arms contribute producers
        // to the outer lock operand (and neither arm exits immediately without reaching site).
        let br_blk = am.insn_to_block[br_idx];
        let site_blk = am.insn_to_block[site.site_idx];
        if am.cfg_analysis.dom.dominates(br_blk, site_blk) && arm0_reaches && arm1_reaches {
            let arm0_prod = am.consumed_producers[outer_idx].iter().any(|&p_bci| {
                am.bci_to_idx.get(&p_bci).is_some_and(|&pi| {
                    cfg_reachable_between(am, arm0, pi, false, false, None)
                        && !cfg_reachable_between(am, arm1, pi, false, false, None)
                })
            });
            let arm1_prod = am.consumed_producers[outer_idx].iter().any(|&p_bci| {
                am.bci_to_idx.get(&p_bci).is_some_and(|&pi| {
                    cfg_reachable_between(am, arm1, pi, false, false, None)
                        && !cfg_reachable_between(am, arm0, pi, false, false, None)
                })
            });
            if arm0_prod && arm1_prod {
                return true;
            }
        }
    }
    false
}

fn is_symmetric_self_type(a: &LockId, b: &LockId) -> Option<String> {
    match (a, b) {
        (LockId::This(t1), LockId::Param(t2, _)) | (LockId::Param(t2, _), LockId::This(t1))
            if t1 == t2 =>
        {
            Some(t1.clone())
        }
        (LockId::Param(t1, s1), LockId::Param(t2, s2)) if t1 == t2 && s1 != s2 => Some(t1.clone()),
        _ => None,
    }
}

fn substitute_lock(lock: &LockId, recv: Option<&ValOrigin>, _callee_owner: &str) -> Option<LockId> {
    match lock {
        LockId::This(_) => {
            if let Some(ro) = recv {
                match ro {
                    ValOrigin::This(c) => Some(LockId::This(c.clone())),
                    ValOrigin::Field(o, n, d) => {
                        Some(LockId::Field(o.clone(), n.clone(), d.clone()))
                    }
                    ValOrigin::Param(t, slot) => Some(LockId::Param(t.clone(), *slot)),
                    ValOrigin::ClassObj(c) => Some(LockId::ClassLock(c.clone())),
                    ValOrigin::Other | ValOrigin::CollectionCheck(..) | ValOrigin::ArithOfField(..) => {
                        None
                    }
                }
            } else {
                None
            }
        }
        LockId::ClassLock(c) => Some(LockId::ClassLock(c.clone())),
        LockId::Field(o, n, d) => Some(LockId::Field(o.clone(), n.clone(), d.clone())),
        LockId::Param(..) | LockId::Opaque(..) => None,
    }
}

/// Maximum number of resolved implementations a virtual/interface call site may have before the
/// LAOG stops expanding it through CHA (only the statically bound implementation, if any, is
/// kept). Megamorphic dispatch (`Supplier.get()`, `Observer.onNext()`, ...) otherwise both
/// explodes the propagation and manufactures cross-implementation lock edges that no single
/// receiver can exhibit.
const LAOG_MAX_CHA_FANOUT: usize = 8;
/// Work budgets (elementary steps) for the three LAOG phases. Exhausting one stops that phase,
/// keeps everything found so far, and records an analysis note instead of hanging.
#[derive(Clone, Copy, Debug)]
struct LaogBudgets {
    propagation: usize,
    edges: usize,
    cycle_search: usize,
}

const LAOG_DEFAULT_BUDGETS: LaogBudgets = LaogBudgets {
    propagation: 20_000_000,
    edges: 5_000_000,
    cycle_search: 2_000_000,
};

type MethodIndex<'m> = HashMap<(&'m str, &'m str, &'m str), usize>;

fn is_subtype_of(prog: &ProgramIndex<'_>, sub: &str, sup: &str) -> bool {
    if sub == sup {
        return true;
    }
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(sub.to_string());
    queue.push_back(sub.to_string());
    while let Some(cls) = queue.pop_front() {
        if cls == sup {
            return true;
        }
        if let Some(cv) = prog.class_map.get(&cls) {
            if let Some(parent) = cv.super_class.as_deref() {
                if visited.insert(parent.to_string()) {
                    queue.push_back(parent.to_string());
                }
            }
            for iface in &cv.interfaces {
                if visited.insert(s(iface).to_string()) {
                    queue.push_back(s(iface).to_string());
                }
            }
        }
    }
    false
}

fn resolve_effective_methods(
    prog: &ProgramIndex<'_>,
    methods: &[AnalyzedMethod<'_>],
    method_index: &MethodIndex<'_>,
    start_type: &str,
    name: &str,
    desc: &str,
) -> Vec<usize> {
    let mut visited = HashSet::new();
    let mut cur = Some(start_type.to_string());
    let mut class_chain = Vec::new();
    while let Some(cls) = cur.take() {
        if !visited.insert(cls.clone()) {
            break;
        }
        if let Some(&idx) = method_index.get(&(cls.as_str(), name, desc)) {
            let flags = methods[idx].method.access_flags;
            let is_instance = (flags & ACC_STATIC) == 0;
            let inherited = cls == start_type || (flags & ACC_PRIVATE) == 0;
            if is_instance && inherited {
                return vec![idx];
            }
        }
        cur = prog
            .class_map
            .get(&cls)
            .and_then(|cv| cv.super_class.as_deref())
            .map(str::to_string);
        class_chain.push(cls);
    }

    let mut iface_visited = HashSet::new();
    let mut iface_stack: Vec<String> = Vec::new();
    for cls in class_chain.iter().rev() {
        if let Some(cv) = prog.class_map.get(cls) {
            for iface in cv.interfaces.iter().rev() {
                let iface_s = s(iface).to_string();
                if !iface_visited.contains(&iface_s) {
                    iface_stack.push(iface_s);
                }
            }
        }
    }

    let mut iface_candidates: Vec<(&str, usize)> = Vec::new();
    while let Some(iface) = iface_stack.pop() {
        if !iface_visited.insert(iface.clone()) {
            continue;
        }
        if let Some(&idx) = method_index.get(&(iface.as_str(), name, desc)) {
            let flags = methods[idx].method.access_flags;
            if (flags & (ACC_ABSTRACT | ACC_STATIC | ACC_PRIVATE)) == 0 {
                iface_candidates.push((s(&methods[idx].cv.this_class), idx));
            }
        }
        if let Some(cv) = prog.class_map.get(&iface) {
            for parent in cv.interfaces.iter().rev() {
                let p_s = s(parent).to_string();
                if !iface_visited.contains(&p_s) {
                    iface_stack.push(p_s);
                }
            }
        }
    }

    iface_candidates
        .iter()
        .filter(|(cls_i, _)| {
            !iface_candidates.iter().any(|(cls_j, _)| {
                cls_j != cls_i
                    && is_subtype_of(prog, cls_j, cls_i)
                    && !is_subtype_of(prog, cls_i, cls_j)
            })
        })
        .map(|(_, idx)| *idx)
        .collect()
}

/// Resolve a call site to the indices of analyzed methods it may execute.
fn resolve_call_targets(
    prog: &ProgramIndex<'_>,
    methods: &[AnalyzedMethod<'_>],
    method_index: &MethodIndex<'_>,
    owner: &str,
    name: &str,
    desc: &str,
    opcode: u8,
) -> Vec<usize> {
    // invokedynamic only creates the lambda/function object; its body does not run here.
    if opcode == OP_INVOKEDYNAMIC {
        return Vec::new();
    }
    if opcode == OP_INVOKESTATIC || opcode == OP_INVOKESPECIAL || name == "<init>" {
        let mut out = Vec::new();
        // Statically bound implementation: the owner, or the nearest superclass declaring it.
        let mut cur = Some(owner.to_string());
        let mut seen = HashSet::new();
        while let Some(cls) = cur.take() {
            if !seen.insert(cls.clone()) {
                break;
            }
            if let Some(&idx) = method_index.get(&(cls.as_str(), name, desc)) {
                out.push(idx);
                break;
            }
            cur = prog
                .class_map
                .get(&cls)
                .and_then(|cv| cv.super_class.as_deref())
                .map(str::to_string);
        }
        if out.is_empty() && opcode == OP_INVOKESPECIAL && name != "<init>" {
            out = resolve_effective_methods(prog, methods, method_index, owner, name, desc);
        }
        return out;
    }

    // Virtual / interface dispatch: effective implementation on `owner` plus effective
    // implementations across reachable subtypes, deduplicated before applying the fanout limit.
    let mut out = Vec::new();
    for idx in resolve_effective_methods(prog, methods, method_index, owner, name, desc) {
        if !out.contains(&idx) {
            out.push(idx);
        }
    }
    let mut overrides = Vec::new();
    let mut work = VecDeque::new();
    let mut seen = HashSet::new();
    seen.insert(owner.to_string());
    work.push_back(owner.to_string());
    while let Some(cls) = work.pop_front() {
        let Some(subs) = prog.subclasses.get(&cls) else {
            continue;
        };
        for sub in subs {
            if !seen.insert(sub.clone()) {
                continue;
            }
            for idx in resolve_effective_methods(prog, methods, method_index, sub, name, desc) {
                if !out.contains(&idx) && !overrides.contains(&idx) {
                    overrides.push(idx);
                    if out.len() + overrides.len() > LAOG_MAX_CHA_FANOUT {
                        return out;
                    }
                }
            }
            work.push_back(sub.clone());
        }
    }
    out.extend(overrides);
    out
}

struct LockInterner<'p, 'a> {
    prog: &'p ProgramIndex<'a>,
    ids: HashMap<LockId, u32>,
    locks: Vec<LockId>,
}

impl<'p, 'a> LockInterner<'p, 'a> {
    fn new(prog: &'p ProgramIndex<'a>) -> Self {
        Self {
            prog,
            ids: HashMap::new(),
            locks: Vec::new(),
        }
    }

    /// Intern a lock, canonicalizing field monitors to the class that DECLARES the field:
    /// `Sub.mutex` and `Base.mutex` (an inherited field referenced through two subclasses, as in
    /// Guava's `Synchronized$*` wrappers) are the same monitor slot, not two locks.
    fn intern(&mut self, lock: &LockId) -> u32 {
        if let Some(&id) = self.ids.get(lock) {
            return id;
        }
        let canon = match lock {
            LockId::Field(owner, name, desc) => {
                match self.prog.resolve_field_flags(owner, name, desc) {
                    Some((decl, _)) if &decl != owner => {
                        LockId::Field(decl, name.clone(), desc.clone())
                    }
                    _ => lock.clone(),
                }
            }
            _ => lock.clone(),
        };
        let id = match self.ids.get(&canon) {
            Some(&id) => id,
            None => {
                let id = u32::try_from(self.locks.len()).unwrap_or(u32::MAX);
                self.ids.insert(canon.clone(), id);
                self.locks.push(canon);
                id
            }
        };
        self.ids.insert(lock.clone(), id);
        id
    }

    fn get(&self, id: u32) -> &LockId {
        &self.locks[id as usize]
    }
}

/// Locks that keep their meaning across a call boundary: `this` (re-targeted to the call's
/// receiver), class literals, and field-held monitors. Parameter / opaque monitors do not.
fn is_portable_lock(lock: &LockId) -> bool {
    matches!(lock, LockId::This(_) | LockId::ClassLock(_) | LockId::Field(..))
}

/// Iterative Tarjan SCC over the interned lock graph.
fn lock_graph_sccs(adj: &BTreeMap<u32, Vec<u32>>) -> Vec<Vec<u32>> {
    let mut index: HashMap<u32, usize> = HashMap::new();
    let mut low: HashMap<u32, usize> = HashMap::new();
    let mut on_stack: HashSet<u32> = HashSet::new();
    let mut stack: Vec<u32> = Vec::new();
    let mut sccs = Vec::new();
    let mut counter = 0usize;
    let empty: Vec<u32> = Vec::new();

    for &root in adj.keys() {
        if index.contains_key(&root) {
            continue;
        }
        index.insert(root, counter);
        low.insert(root, counter);
        counter += 1;
        stack.push(root);
        on_stack.insert(root);
        let mut call: Vec<(u32, usize)> = vec![(root, 0)];
        while let Some(&(v, pos)) = call.last() {
            let succs = adj.get(&v).unwrap_or(&empty);
            if pos < succs.len() {
                if let Some(top) = call.last_mut() {
                    top.1 += 1;
                }
                let w = succs[pos];
                if !index.contains_key(&w) {
                    index.insert(w, counter);
                    low.insert(w, counter);
                    counter += 1;
                    stack.push(w);
                    on_stack.insert(w);
                    call.push((w, 0));
                } else if on_stack.contains(&w) {
                    let iw = index[&w];
                    if let Some(lv) = low.get_mut(&v) {
                        *lv = (*lv).min(iw);
                    }
                }
            } else {
                call.pop();
                let lv = low[&v];
                if let Some(&(parent, _)) = call.last() {
                    if let Some(lp) = low.get_mut(&parent) {
                        *lp = (*lp).min(lv);
                    }
                }
                if lv == index[&v] {
                    let mut comp = Vec::new();
                    while let Some(x) = stack.pop() {
                        on_stack.remove(&x);
                        comp.push(x);
                        if x == v {
                            break;
                        }
                    }
                    comp.sort_unstable();
                    sccs.push(comp);
                }
            }
        }
    }
    sccs
}

#[derive(Clone, Debug)]
struct EdgeWitness {
    class_name: String,
    method_name: String,
    descriptor: String,
    source_file: Option<String>,
    line: Option<u16>,
    bci: u32,
}

fn detect_laog_cycles(
    methods: &[AnalyzedMethod<'_>],
    prog: &ProgramIndex<'_>,
    budgets: LaogBudgets,
    out: &mut Vec<ConcurrencyFinding>,
    notes: &mut Vec<String>,
) {
    let n = methods.len();
    let mut interner = LockInterner::new(prog);
    let mut method_index: MethodIndex<'_> = HashMap::with_capacity(n);
    for (i, am) in methods.iter().enumerate() {
        method_index
            .entry((s(&am.cv.this_class), s(&am.method.name), s(&am.method.descriptor)))
            .or_insert(i);
    }

    // Direct portable locks acquired by each method (including the ACC_SYNCHRONIZED entry lock).
    let mut trans: Vec<HashSet<u32>> = vec![HashSet::new(); n];
    for (i, am) in methods.iter().enumerate() {
        if (am.method.access_flags & ACC_SYNCHRONIZED) != 0 {
            let cls = s(&am.cv.this_class).to_string();
            let lock = if (am.method.access_flags & ACC_STATIC) != 0 {
                LockId::ClassLock(cls)
            } else {
                LockId::This(cls)
            };
            trans[i].insert(interner.intern(&lock));
        }
        for acq in &am.lock_acquires {
            if is_portable_lock(&acq.lock) {
                trans[i].insert(interner.intern(&acq.lock));
            }
        }
    }

    // Resolve every call site once (memoized per distinct target signature) and record the
    // receiver lock `this` maps to at that site.
    let mut target_cache: HashMap<(&str, &str, &str, u8), Vec<usize>> = HashMap::new();
    let mut sites: Vec<Vec<(Vec<usize>, Option<u32>)>> = Vec::with_capacity(n);
    let mut callers: Vec<Vec<(usize, Option<u32>)>> = vec![Vec::new(); n];
    for (i, am) in methods.iter().enumerate() {
        let mut msites = Vec::with_capacity(am.calls.len());
        for call in &am.calls {
            let key = (
                call.owner.as_str(),
                call.name.as_str(),
                call.descriptor.as_str(),
                call.opcode,
            );
            let targets = target_cache
                .entry(key)
                .or_insert_with(|| {
                    resolve_call_targets(prog, methods, &method_index, key.0, key.1, key.2, key.3)
                })
                .clone();
            let recv = if targets.is_empty() {
                None
            } else {
                substitute_lock(&LockId::This(String::new()), call.receiver_origin.as_ref(), "")
                    .map(|l| interner.intern(&l))
            };
            for &t in &targets {
                callers[t].push((i, recv));
            }
            msites.push((targets, recv));
        }
        sites.push(msites);
    }
    for c in &mut callers {
        c.sort_unstable();
        c.dedup();
    }

    // Worklist propagation of transitive acquire sets over the reverse call graph: each lock
    // crosses each call edge at most once.
    let mut delta: Vec<Vec<u32>> = trans
        .iter()
        .map(|set| {
            let mut v: Vec<u32> = set.iter().copied().collect();
            v.sort_unstable();
            v
        })
        .collect();
    let mut queued = vec![false; n];
    let mut queue = VecDeque::new();
    for (i, d) in delta.iter().enumerate() {
        if !d.is_empty() {
            queued[i] = true;
            queue.push_back(i);
        }
    }
    let mut work = 0usize;
    'prop: while let Some(m) = queue.pop_front() {
        queued[m] = false;
        let d = std::mem::take(&mut delta[m]);
        for &(caller, recv) in &callers[m] {
            for &l in &d {
                work += 1;
                if work > budgets.propagation {
                    notes.push(format!(
                        "lock-order analysis: interprocedural propagation stopped after {} steps; lock_acquisition_order_cycle results may be incomplete",
                        budgets.propagation
                    ));
                    break 'prop;
                }
                let mapped = if matches!(interner.get(l), LockId::This(_)) {
                    match recv {
                        Some(r) if is_portable_lock(interner.get(r)) => r,
                        _ => continue,
                    }
                } else {
                    l
                };
                if trans[caller].insert(mapped) {
                    delta[caller].push(mapped);
                    if !queued[caller] {
                        queued[caller] = true;
                        queue.push_back(caller);
                    }
                }
            }
        }
    }
    let trans: Vec<Vec<u32>> = trans
        .into_iter()
        .map(|set| {
            let mut v: Vec<u32> = set.into_iter().collect();
            v.sort_unstable();
            v
        })
        .collect();

    let mut graph: BTreeMap<u32, BTreeMap<u32, EdgeWitness>> = BTreeMap::new();
    let mut reported_symmetric: HashSet<(usize, String)> = HashSet::new();
    let mut edge_work = 0usize;

    'edges: for (i, am) in methods.iter().enumerate() {
        let has_nested = am.lock_acquires.iter().any(|a| !a.held_before.is_empty())
            || am.calls.iter().any(|c| !c.held_locks.is_empty());
        if !has_nested {
            continue;
        }
        let mkey = (
            s(&am.cv.this_class).to_string(),
            s(&am.method.name).to_string(),
            s(&am.method.descriptor).to_string(),
        );
        let tie_branches = collect_tiebreaker_branches(am);
        let mut sym_sites: Vec<SymmetricSite> = Vec::new();
        if !tie_branches.is_empty() {
            for acq in &am.lock_acquires {
                if acq.held_before.is_empty() {
                    continue;
                }
                let Some(&site_idx) = am.bci_to_idx.get(&acq.bci) else {
                    continue;
                };
                let inner_id = interner.intern(&acq.lock);
                let must_held_ids: Vec<u32> = acq
                    .must_held_before
                    .iter()
                    .map(|l| interner.intern(l))
                    .collect();
                if must_held_ids.contains(&inner_id) {
                    continue;
                }
                for outer in &acq.held_before {
                    if interner.intern(outer) == inner_id {
                        continue;
                    }
                    if let Some(self_ty) = is_symmetric_self_type(outer, &acq.lock) {
                        let has_tie_lock = acq.held_before.iter().any(|h| {
                            h != outer
                                && is_symmetric_self_type(h, &acq.lock).as_deref()
                                    != Some(self_ty.as_str())
                                && is_symmetric_self_type(h, outer).as_deref()
                                    != Some(self_ty.as_str())
                        });
                        sym_sites.push(SymmetricSite {
                            site_idx,
                            outer_idx: find_outer_acquire_idx(am, outer, site_idx),
                            self_ty,
                            outer: outer.clone(),
                            inner: acq.lock.clone(),
                            has_tie_lock,
                        });
                    }
                }
            }
            for (ci, call) in am.calls.iter().enumerate() {
                if call.held_locks.is_empty() {
                    continue;
                }
                let Some(&site_idx) = am.bci_to_idx.get(&call.bci) else {
                    continue;
                };
                let (targets, recv) = &sites[i][ci];
                if targets.is_empty() {
                    continue;
                }
                let outer_ids: Vec<u32> = call.held_locks.iter().map(|l| interner.intern(l)).collect();
                let must_outer_ids: Vec<u32> = call
                    .must_held_locks
                    .iter()
                    .map(|l| interner.intern(l))
                    .collect();
                for &t in targets {
                    for &raw in &trans[t] {
                        let inner_id = if matches!(interner.get(raw), LockId::This(_)) {
                            match recv {
                                Some(r) => *r,
                                None => continue,
                            }
                        } else {
                            raw
                        };
                        if must_outer_ids.contains(&inner_id) {
                            continue;
                        }
                        let inner = interner.get(inner_id);
                        for (outer, &outer_id) in call.held_locks.iter().zip(&outer_ids) {
                            if outer_id == inner_id {
                                continue;
                            }
                            if let Some(self_ty) = is_symmetric_self_type(outer, inner) {
                                let has_tie_lock = call.held_locks.iter().any(|h| {
                                    h != outer
                                        && is_symmetric_self_type(h, inner).as_deref()
                                            != Some(self_ty.as_str())
                                        && is_symmetric_self_type(h, outer).as_deref()
                                            != Some(self_ty.as_str())
                                });
                                sym_sites.push(SymmetricSite {
                                    site_idx,
                                    outer_idx: find_outer_acquire_idx(am, outer, site_idx),
                                    self_ty,
                                    outer: outer.clone(),
                                    inner: inner.clone(),
                                    has_tie_lock,
                                });
                            }
                        }
                    }
                }
            }
        }

        // Intra-method nested locks.
        for acq in &am.lock_acquires {
            if acq.held_before.is_empty() {
                continue;
            }
            let inner_id = interner.intern(&acq.lock);
            let held_ids: Vec<u32> = acq.held_before.iter().map(|l| interner.intern(l)).collect();
            let must_held_ids: Vec<u32> = acq
                .must_held_before
                .iter()
                .map(|l| interner.intern(l))
                .collect();
            // Re-entrant acquisition of a monitor already definitely held orders nothing.
            if must_held_ids.contains(&inner_id) {
                continue;
            }
            let site_idx_opt = am.bci_to_idx.get(&acq.bci).copied();
            for (outer, &outer_id) in acq.held_before.iter().zip(&held_ids) {
                if outer_id == inner_id {
                    continue;
                }
                if let Some(self_ty) = is_symmetric_self_type(outer, &acq.lock) {
                    let controlled = site_idx_opt.is_some_and(|site_idx| {
                        let has_tie_lock = acq.held_before.iter().any(|h| {
                            h != outer
                                && is_symmetric_self_type(h, &acq.lock).as_deref()
                                    != Some(self_ty.as_str())
                                && is_symmetric_self_type(h, outer).as_deref()
                                    != Some(self_ty.as_str())
                        });
                        let site = SymmetricSite {
                            site_idx,
                            outer_idx: find_outer_acquire_idx(am, outer, site_idx),
                            self_ty: self_ty.clone(),
                            outer: outer.clone(),
                            inner: acq.lock.clone(),
                            has_tie_lock,
                        };
                        tiebreaker_controls_site(am, &site, &sym_sites, &tie_branches)
                    });
                    if !controlled && reported_symmetric.insert((i, self_ty.clone())) {
                        let ty_dot = self_ty.replace('/', ".");
                        out.push(make_finding(
                            am,
                            ConcurrencyBugKind::LockAcquisitionOrderCycle,
                            "high",
                            acq.bci,
                            format!("{ty_dot} <-> {ty_dot}"),
                            format!(
                                "Symmetric self-type lock inversion in {}.{}: acquires {} while holding {} without tie-breaking order",
                                mkey.0.replace('/', "."),
                                mkey.1,
                                acq.lock.display_label(),
                                outer.display_label()
                            ),
                            "Order the two locks consistently using `System.identityHashCode` or a unique monotonic ID field.".to_string(),
                            vec![
                                format!("outer_lock:{}", outer.display_label()),
                                format!("inner_lock@{}:{}", acq.bci, acq.lock.display_label()),
                            ],
                        ));
                    }
                    continue;
                }
                graph
                    .entry(outer_id)
                    .or_default()
                    .entry(inner_id)
                    .or_insert_with(|| EdgeWitness {
                        class_name: s(&am.cv.this_class).replace('/', "."),
                        method_name: mkey.1.clone(),
                        descriptor: mkey.2.clone(),
                        source_file: am.cv.source_file.as_deref().map(str::to_string),
                        line: acq.line,
                        bci: acq.bci,
                    });
            }
        }

        // Interprocedural call edges under held locks.
        for (ci, call) in am.calls.iter().enumerate() {
            if call.held_locks.is_empty() {
                continue;
            }
            let (targets, recv) = &sites[i][ci];
            if targets.is_empty() {
                continue;
            }
            let site_idx_opt = am.bci_to_idx.get(&call.bci).copied();
            let outer_ids: Vec<u32> = call.held_locks.iter().map(|l| interner.intern(l)).collect();
            let must_outer_ids: Vec<u32> = call
                .must_held_locks
                .iter()
                .map(|l| interner.intern(l))
                .collect();
            for &t in targets {
                let callee_name = s(&methods[t].method.name);
                let callee_cls = s(&methods[t].cv.this_class);
                for &raw in &trans[t] {
                    let inner_id = if matches!(interner.get(raw), LockId::This(_)) {
                        match recv {
                            Some(r) => *r,
                            None => continue,
                        }
                    } else {
                        raw
                    };
                    // Re-entrant acquisition (e.g. okhttp `newStream` holding `writer` calls
                    // `shutdown()`, which takes `writer` again) adds no ordering when already
                    // definitely held.
                    if must_outer_ids.contains(&inner_id) {
                        continue;
                    }
                    let inner = interner.get(inner_id);
                    for (outer, &outer_id) in call.held_locks.iter().zip(&outer_ids) {
                        edge_work += 1;
                        if edge_work > budgets.edges {
                            notes.push(format!(
                                "lock-order analysis: lock-graph construction stopped after {} steps; lock_acquisition_order_cycle results may be incomplete",
                                budgets.edges
                            ));
                            break 'edges;
                        }
                        if outer_id == inner_id {
                            continue;
                        }
                        if let Some(self_ty) = is_symmetric_self_type(outer, inner) {
                            let controlled = site_idx_opt.is_some_and(|site_idx| {
                                let has_tie_lock = call.held_locks.iter().any(|h| {
                                    h != outer
                                        && is_symmetric_self_type(h, inner).as_deref()
                                            != Some(self_ty.as_str())
                                        && is_symmetric_self_type(h, outer).as_deref()
                                            != Some(self_ty.as_str())
                                });
                                let site = SymmetricSite {
                                    site_idx,
                                    outer_idx: find_outer_acquire_idx(am, outer, site_idx),
                                    self_ty: self_ty.clone(),
                                    outer: outer.clone(),
                                    inner: inner.clone(),
                                    has_tie_lock,
                                };
                                tiebreaker_controls_site(am, &site, &sym_sites, &tie_branches)
                            });
                            if !controlled && reported_symmetric.insert((i, self_ty.clone())) {
                                let ty_dot = self_ty.replace('/', ".");
                                out.push(make_finding(
                                    am,
                                    ConcurrencyBugKind::LockAcquisitionOrderCycle,
                                    "high",
                                    call.bci,
                                    format!("{ty_dot} <-> {ty_dot}"),
                                    format!(
                                        "Interprocedural symmetric lock inversion across {} -> {}: acquires {} while holding {}",
                                        mkey.1,
                                        callee_name,
                                        inner.display_label(),
                                        outer.display_label()
                                    ),
                                    "Order the two locks consistently using `System.identityHashCode` or a unique monotonic ID field.".to_string(),
                                    vec![
                                        format!("outer_lock:{}", outer.display_label()),
                                        format!("call@{}:{}#{}", call.bci, callee_cls.replace('/', "."), callee_name),
                                        format!("inner_lock:{}", inner.display_label()),
                                    ],
                                ));
                            }
                            continue;
                        }
                        graph
                            .entry(outer_id)
                            .or_default()
                            .entry(inner_id)
                            .or_insert_with(|| EdgeWitness {
                                class_name: s(&am.cv.this_class).replace('/', "."),
                                method_name: mkey.1.clone(),
                                descriptor: mkey.2.clone(),
                                source_file: am.cv.source_file.as_deref().map(str::to_string),
                                line: call.line,
                                bci: call.bci,
                            });
                    }
                }
            }
        }
    }

    // Elementary cycle search, restricted to non-trivial strongly connected components.
    let adj: BTreeMap<u32, Vec<u32>> = graph
        .iter()
        .map(|(&k, v)| (k, v.keys().copied().collect()))
        .collect();
    let mut search = CycleSearch {
        graph: &graph,
        locks: &interner.locks,
        in_scc: HashSet::new(),
        path: Vec::new(),
        edges: Vec::new(),
        seen: HashSet::new(),
        budget: budgets.cycle_search,
        exhausted: false,
        out,
    };
    'scc: for comp in lock_graph_sccs(&adj) {
        if comp.len() < 2 {
            continue;
        }
        search.in_scc = comp.iter().copied().collect();
        for &start in &comp {
            search.path.clear();
            search.edges.clear();
            search.path.push(start);
            search.dfs(start, start);
            if search.exhausted {
                break 'scc;
            }
        }
    }
    if search.exhausted {
        notes.push(format!(
            "lock-order analysis: cycle enumeration stopped after {} steps; lock_acquisition_order_cycle results may be incomplete",
            budgets.cycle_search
        ));
    }
}

/// Bounded elementary-cycle enumeration over one SCC at a time, deduplicated by node set.
struct CycleSearch<'g, 'o> {
    graph: &'g BTreeMap<u32, BTreeMap<u32, EdgeWitness>>,
    locks: &'g [LockId],
    in_scc: HashSet<u32>,
    path: Vec<u32>,
    edges: Vec<&'g EdgeWitness>,
    seen: HashSet<Vec<u32>>,
    budget: usize,
    exhausted: bool,
    out: &'o mut Vec<ConcurrencyFinding>,
}

impl<'g> CycleSearch<'g, '_> {
    /// Enumerate elementary cycles through `start` whose other nodes all have larger ids, so each
    /// cycle is visited from exactly one start node.
    fn dfs(&mut self, start: u32, cur: u32) {
        if self.path.len() > 8 || self.exhausted {
            return;
        }
        let graph = self.graph;
        let Some(neighbors) = graph.get(&cur) else {
            return;
        };
        for (&next, witness) in neighbors {
            if self.budget == 0 {
                self.exhausted = true;
                return;
            }
            self.budget -= 1;
            if next == start && self.path.len() >= 2 {
                self.emit(witness);
            } else if next > start && self.in_scc.contains(&next) && !self.path.contains(&next) {
                self.path.push(next);
                self.edges.push(witness);
                self.dfs(start, next);
                self.edges.pop();
                self.path.pop();
            }
        }
    }

    fn emit(&mut self, closing: &'g EdgeWitness) {
        let locks = self.locks;
        let label = |id: u32| locks[id as usize].display_label();
        // Canonical rotation: start at the lexicographically smallest LockId.
        let min_pos = self
            .path
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| locks[**a as usize].cmp(&locks[**b as usize]))
            .map(|(i, _)| i)
            .unwrap_or(0);
        let mut canonical = Vec::with_capacity(self.path.len());
        canonical.extend_from_slice(&self.path[min_pos..]);
        canonical.extend_from_slice(&self.path[..min_pos]);
        // One finding per distinct lock set: other orderings of the same locks are the same
        // ordering problem.
        let mut node_set = self.path.clone();
        node_set.sort_unstable();
        if !self.seen.insert(node_set) {
            return;
        }
        let mut all_edges = self.edges.clone();
        all_edges.push(closing);
        let anchor = all_edges[0];
        let cycle_str = canonical
            .iter()
            .chain(std::iter::once(&canonical[0]))
            .map(|&id| label(id))
            .collect::<Vec<_>>()
            .join(" -> ");
        let witness_chain = self
            .path
            .iter()
            .zip(all_edges.iter())
            .map(|(&l, e)| {
                format!(
                    "{}#{}@{} acquires after {}",
                    e.class_name,
                    e.method_name,
                    e.bci,
                    label(l)
                )
            })
            .collect();
        self.out.push(ConcurrencyFinding {
            kind: ConcurrencyBugKind::LockAcquisitionOrderCycle,
            severity: "high".to_string(),
            class_name: anchor.class_name.clone(),
            method_name: anchor.method_name.clone(),
            descriptor: anchor.descriptor.clone(),
            source_file: anchor.source_file.clone(),
            line: anchor.line,
            bci: anchor.bci,
            field_or_lock: cycle_str.clone(),
            description: format!("Lock-acquisition order cycle detected: {cycle_str}"),
            remediation: "Enforce a global total order across all locks in this cycle.".to_string(),
            witness_chain,
        });
    }
}

// ---------------------------------------------------------------------------
// Entry locksets of non-overridable helpers
// ---------------------------------------------------------------------------

/// Must-lockset over the call graph for methods that can only be called from code we see:
/// private methods and synthetic `access$NNN` accessors. If EVERY call site of such a method
/// holds a lock (the caller is `synchronized`, the call sits at lock depth > 0, or the caller
/// itself inherits an entry lock), the helper runs with a lock held and its minimum lock depth is
/// raised by one. Greatest fixpoint, so mutually recursive helpers called only under a lock stay
/// locked. Uncalled helpers (reflection, dead code) and public/protected/package methods keep
/// their own depth (unknown callers). Lambda bodies are deliberately excluded: creating a lambda
/// under a lock does not mean its body runs under that lock.
fn inherit_caller_entry_locks(methods: &mut [AnalyzedMethod<'_>]) {
    let n = methods.len();
    let is_candidate = |am: &AnalyzedMethod<'_>| {
        let name = s(&am.method.name);
        let flags = am.method.access_flags;
        if name == "<init>" || name == "<clinit>" || (flags & ACC_SYNCHRONIZED) != 0 {
            return false;
        }
        ((flags & ACC_PRIVATE) != 0 && !name.starts_with("lambda$"))
            || ((flags & ACC_SYNTHETIC) != 0
                && (flags & ACC_STATIC) != 0
                && name.starts_with("access$"))
    };
    let mut index: HashMap<(String, String, String), usize> = HashMap::new();
    for (i, am) in methods.iter().enumerate() {
        if is_candidate(am) {
            index.insert(
                (
                    s(&am.cv.this_class).to_string(),
                    s(&am.method.name).to_string(),
                    s(&am.method.descriptor).to_string(),
                ),
                i,
            );
        }
    }
    if index.is_empty() {
        return;
    }
    // sites[callee] = (caller, call site holds any lock, call site holds static-protecting lock)
    let mut sites: Vec<Vec<(usize, bool, bool)>> = vec![Vec::new(); n];
    let mut escaped_or_unlocked = vec![false; n];
    for (caller, am) in methods.iter().enumerate() {
        for insn in &am.insns {
            if insn.opcode == OP_INVOKEDYNAMIC {
                let cp_idx = match insn.operand {
                    Operand::CpIndex(idx) | Operand::InvokeDynamic { cp_index: idx } => Some(idx),
                    _ => None,
                };
                if let Some(lt) = cp_idx.and_then(|idx| am.cv.resolve_invokedynamic_target(idx)) {
                    let key = (lt.impl_owner, lt.impl_name, lt.impl_descriptor);
                    if let Some(&callee) = index.get(&key) {
                        escaped_or_unlocked[callee] = true;
                    }
                }
            }
        }
        for call in &am.calls {
            if call.opcode == OP_INVOKEDYNAMIC {
                let key = (call.owner.clone(), call.name.clone(), call.descriptor.clone());
                if let Some(&callee) = index.get(&key) {
                    escaped_or_unlocked[callee] = true;
                }
                continue;
            }
            let key = (call.owner.clone(), call.name.clone(), call.descriptor.clone());
            if let Some(&callee) = index.get(&key) {
                let idx_opt = am.bci_to_idx.get(&call.bci).copied();
                let locked = idx_opt.is_some_and(|idx| am.min_lock_depth[idx] > 0);
                let static_locked = idx_opt.is_some_and(|idx| am.min_static_lock_depth[idx] > 0);
                sites[callee].push((caller, locked, static_locked));
            }
        }
    }
    let mut entry_locked: Vec<bool> = (0..n)
        .map(|i| !escaped_or_unlocked[i] && !sites[i].is_empty())
        .collect();
    let mut entry_static_locked = entry_locked.clone();
    loop {
        let mut changed = false;
        for m in 0..n {
            if entry_locked[m]
                && sites[m]
                    .iter()
                    .any(|&(caller, locked, _)| !locked && !entry_locked[caller])
            {
                entry_locked[m] = false;
                changed = true;
            }
            if entry_static_locked[m]
                && sites[m]
                    .iter()
                    .any(|&(caller, _, static_locked)| !static_locked && !entry_static_locked[caller])
            {
                entry_static_locked[m] = false;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for (am, (locked, static_locked)) in methods
        .iter_mut()
        .zip(entry_locked.into_iter().zip(entry_static_locked))
    {
        if locked {
            for d in &mut am.min_lock_depth {
                *d += 1;
            }
            am.cfg_analysis.mark_all_locked(&am.blocks);
        }
        if static_locked {
            for d in &mut am.min_static_lock_depth {
                *d += 1;
            }
            am.cfg_analysis.mark_all_static_locked(&am.blocks);
        }
    }
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

pub fn run_concurrency_detectors(classes: &[ClassView<'_>]) -> Result<Vec<ConcurrencyFinding>> {
    let (findings, notes) = run_concurrency_detectors_with_notes(classes)?;
    // Budget exhaustion must never be silent: surface it even through the notes-less API.
    for note in &notes {
        eprintln!("rewind: audit note: {note}");
    }
    Ok(findings)
}

/// Like [`run_concurrency_detectors`], additionally returning analysis notes (for example when a
/// work budget was exhausted and results are therefore incomplete).
pub fn run_concurrency_detectors_with_notes(
    classes: &[ClassView<'_>],
) -> Result<(Vec<ConcurrencyFinding>, Vec<String>)> {
    run_concurrency_detectors_with_summary(classes, None)
}

/// Like [`run_concurrency_detectors_with_notes`], additionally accepting a precomputed
/// [`ClasspathSummary`] to filter effectively-final fields and pure helper calls in spin loops.
pub fn run_concurrency_detectors_with_summary(
    classes: &[ClassView<'_>],
    summary: Option<&super::cha_summary::ClasspathSummary>,
) -> Result<(Vec<ConcurrencyFinding>, Vec<String>)> {
    run_detectors_with_budgets_and_summary(classes, LAOG_DEFAULT_BUDGETS, summary)
}

fn run_detectors_with_budgets(
    classes: &[ClassView<'_>],
    laog_budgets: LaogBudgets,
) -> Result<(Vec<ConcurrencyFinding>, Vec<String>)> {
    run_detectors_with_budgets_and_summary(classes, laog_budgets, None)
}

fn run_detectors_with_budgets_and_summary(
    classes: &[ClassView<'_>],
    laog_budgets: LaogBudgets,
    summary: Option<&super::cha_summary::ClasspathSummary>,
) -> Result<(Vec<ConcurrencyFinding>, Vec<String>)> {
    let mut notes = Vec::new();
    let prog = ProgramIndex::build(classes);
    let summary_lookup = summary.map(SummaryLookup::from_summary);
    let mut analyzed = Vec::new();
    for cv in classes {
        for method in &cv.methods {
            if let Some(code) = method.code.as_ref() {
                analyzed.push(analyze_method_for_detectors(&prog, cv, method, code)?);
            }
        }
    }

    inherit_caller_entry_locks(&mut analyzed);
    let cta_evidence = CtaEvidence::collect(&analyzed, &prog);

    let mut findings = Vec::new();
    let mut dcl_reported = HashSet::new();
    let mut rmw_reported = HashSet::new();

    for am in &analyzed {
        detect_missing_volatile_spin_loops(am, &prog, summary_lookup.as_ref(), &mut findings);
        detect_broken_dcl(am, &prog, &mut dcl_reported, &mut findings);
        detect_non_atomic_volatile_rmw(am, &prog, &mut rmw_reported, &mut findings);
    }

    for am in &analyzed {
        detect_unsynchronized_cta(
            am,
            &prog,
            &cta_evidence,
            &dcl_reported,
            &rmw_reported,
            &mut findings,
        );
    }

    detect_laog_cycles(&analyzed, &prog, laog_budgets, &mut findings, &mut notes);

    findings.sort_by(|a, b| {
        (
            a.kind,
            &a.class_name,
            &a.method_name,
            &a.descriptor,
            a.bci,
            &a.field_or_lock,
        )
            .cmp(&(
                b.kind,
                &b.class_name,
                &b.method_name,
                &b.descriptor,
                b.bci,
                &b.field_or_lock,
            ))
    });

    Ok((findings, notes))
}

// ---------------------------------------------------------------------------
// Unit tests (positive + clean negative cases for all 5 detectors)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::parser::parse_class;

    const OP_ILOAD_1: u8 = 0x1B;
    const OP_ILOAD_2: u8 = 0x1C;
    const OP_ILOAD_3: u8 = 0x1D;
    const OP_ALOAD_1: u8 = 0x2B;
    const OP_ALOAD_2: u8 = 0x2C;
    const OP_ISTORE_1: u8 = 0x3C;
    const OP_ISTORE_2: u8 = 0x3D;
    const OP_ISTORE_3: u8 = 0x3E;
    const OP_ASTORE_1: u8 = 0x4C;
    const OP_IFGE: u8 = 0x9C;
    const OP_IF_ICMPGE: u8 = 0xA2;
    const OP_ARETURN: u8 = 0xB0;

    struct MiniClassBuilder {
        this_class: String,
        super_class: String,
        nest_host: Option<String>,
        cp: Vec<CpItem>,
        fields: Vec<(u16, String, String)>,
        methods: Vec<MiniMethod>,
        bootstrap_methods: Vec<(u16, Vec<u16>)>,
    }

    #[derive(Clone, Eq, PartialEq)]
    enum CpItem {
        Utf8(String),
        Class(u16),
        NameAndType(u16, u16),
        Fieldref(u16, u16),
        Methodref(u16, u16),
        InterfaceMethodref(u16, u16),
        MethodHandle(u8, u16),
        MethodType(u16),
        InvokeDynamic(u16, u16),
    }

    struct MiniMethod {
        access_flags: u16,
        name: String,
        descriptor: String,
        max_stack: u16,
        max_locals: u16,
        code: Vec<u8>,
        exception_table: Vec<(u16, u16, u16, Option<u16>)>,
        line_numbers: Vec<(u16, u16)>,
    }

    impl MiniClassBuilder {
        fn new(this_class: &str, super_class: &str) -> Self {
            Self {
                this_class: this_class.to_string(),
                super_class: super_class.to_string(),
                nest_host: None,
                cp: Vec::new(),
                fields: Vec::new(),
                methods: Vec::new(),
                bootstrap_methods: Vec::new(),
            }
        }

        fn set_nest_host(&mut self, host: &str) {
            self.nest_host = Some(host.to_string());
        }

        fn add_cp(&mut self, item: CpItem) -> u16 {
            if let Some(pos) = self.cp.iter().position(|e| e == &item) {
                return (pos + 1) as u16;
            }
            self.cp.push(item);
            self.cp.len() as u16
        }

        fn utf8(&mut self, s: &str) -> u16 {
            self.add_cp(CpItem::Utf8(s.to_string()))
        }

        fn class(&mut self, name: &str) -> u16 {
            let u = self.utf8(name);
            self.add_cp(CpItem::Class(u))
        }

        fn fieldref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            let c = self.class(owner);
            let n = self.utf8(name);
            let d = self.utf8(desc);
            let nt = self.add_cp(CpItem::NameAndType(n, d));
            self.add_cp(CpItem::Fieldref(c, nt))
        }

        fn methodref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            let c = self.class(owner);
            let n = self.utf8(name);
            let d = self.utf8(desc);
            let nt = self.add_cp(CpItem::NameAndType(n, d));
            self.add_cp(CpItem::Methodref(c, nt))
        }

        fn iface_methodref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            let c = self.class(owner);
            let n = self.utf8(name);
            let d = self.utf8(desc);
            let nt = self.add_cp(CpItem::NameAndType(n, d));
            self.add_cp(CpItem::InterfaceMethodref(c, nt))
        }

        fn method_handle(&mut self, ref_kind: u8, owner: &str, name: &str, desc: &str) -> u16 {
            let mr = self.methodref(owner, name, desc);
            self.add_cp(CpItem::MethodHandle(ref_kind, mr))
        }

        fn method_type(&mut self, desc: &str) -> u16 {
            let d = self.utf8(desc);
            self.add_cp(CpItem::MethodType(d))
        }

        fn bootstrap_method(&mut self, method_ref: u16, arguments: Vec<u16>) -> u16 {
            let idx = self.bootstrap_methods.len() as u16;
            self.bootstrap_methods.push((method_ref, arguments));
            idx
        }

        fn invoke_dynamic(&mut self, bsm_idx: u16, name: &str, desc: &str) -> u16 {
            let n = self.utf8(name);
            let d = self.utf8(desc);
            let nt = self.add_cp(CpItem::NameAndType(n, d));
            self.add_cp(CpItem::InvokeDynamic(bsm_idx, nt))
        }

        fn add_field(&mut self, flags: u16, name: &str, desc: &str) {
            self.fields
                .push((flags, name.to_string(), desc.to_string()));
        }

        fn add_method(
            &mut self,
            access_flags: u16,
            name: &str,
            descriptor: String,
            max_stack: u16,
            max_locals: u16,
            code: Vec<u8>,
            line_numbers: Vec<(u16, u16)>,
        ) {
            self.add_method_with_exc(
                access_flags,
                name,
                descriptor,
                max_stack,
                max_locals,
                code,
                Vec::new(),
                line_numbers,
            );
        }

        #[allow(clippy::too_many_arguments)]
        fn add_method_with_exc(
            &mut self,
            access_flags: u16,
            name: &str,
            descriptor: String,
            max_stack: u16,
            max_locals: u16,
            code: Vec<u8>,
            exception_table: Vec<(u16, u16, u16, Option<u16>)>,
            line_numbers: Vec<(u16, u16)>,
        ) {
            self.methods.push(MiniMethod {
                access_flags,
                name: name.to_string(),
                descriptor,
                max_stack,
                max_locals,
                code,
                exception_table,
                line_numbers,
            });
        }

        fn build(mut self) -> Vec<u8> {
            let this_idx = self.class(&self.this_class.clone());
            let super_idx = self.class(&self.super_class.clone());
            let code_attr_name = self.utf8("Code");
            let lnt_attr_name = self.utf8("LineNumberTable");
            let bsm_attr_name = if !self.bootstrap_methods.is_empty() {
                Some(self.utf8("BootstrapMethods"))
            } else {
                None
            };
            let nest_host_attr = self
                .nest_host
                .clone()
                .map(|host| (self.utf8("NestHost"), self.class(&host)));

            let mut field_cp_indices = Vec::new();
            for (_, name, desc) in self.fields.clone() {
                field_cp_indices.push((self.utf8(&name), self.utf8(&desc)));
            }
            let method_names: Vec<(String, String)> = self
                .methods
                .iter()
                .map(|m| (m.name.clone(), m.descriptor.clone()))
                .collect();
            let mut method_cp_indices = Vec::new();
            for (n, d) in method_names {
                let n_idx = self.utf8(&n);
                let d_idx = self.utf8(&d);
                method_cp_indices.push((n_idx, d_idx));
            }

            let mut out = Vec::new();
            out.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&61u16.to_be_bytes());
            out.extend_from_slice(&((self.cp.len() + 1) as u16).to_be_bytes());

            for item in &self.cp {
                match item {
                    CpItem::Utf8(s) => {
                        out.push(1);
                        out.extend_from_slice(&(s.len() as u16).to_be_bytes());
                        out.extend_from_slice(s.as_bytes());
                    }
                    CpItem::Class(name_idx) => {
                        out.push(7);
                        out.extend_from_slice(&name_idx.to_be_bytes());
                    }
                    CpItem::Fieldref(c, nt) => {
                        out.push(9);
                        out.extend_from_slice(&c.to_be_bytes());
                        out.extend_from_slice(&nt.to_be_bytes());
                    }
                    CpItem::Methodref(c, nt) => {
                        out.push(10);
                        out.extend_from_slice(&c.to_be_bytes());
                        out.extend_from_slice(&nt.to_be_bytes());
                    }
                    CpItem::InterfaceMethodref(c, nt) => {
                        out.push(11);
                        out.extend_from_slice(&c.to_be_bytes());
                        out.extend_from_slice(&nt.to_be_bytes());
                    }
                    CpItem::NameAndType(n, d) => {
                        out.push(12);
                        out.extend_from_slice(&n.to_be_bytes());
                        out.extend_from_slice(&d.to_be_bytes());
                    }
                    CpItem::MethodHandle(ref_kind, ref_idx) => {
                        out.push(15);
                        out.push(*ref_kind);
                        out.extend_from_slice(&ref_idx.to_be_bytes());
                    }
                    CpItem::MethodType(desc_idx) => {
                        out.push(16);
                        out.extend_from_slice(&desc_idx.to_be_bytes());
                    }
                    CpItem::InvokeDynamic(bsm_idx, nat_idx) => {
                        out.push(18);
                        out.extend_from_slice(&bsm_idx.to_be_bytes());
                        out.extend_from_slice(&nat_idx.to_be_bytes());
                    }
                }
            }

            out.extend_from_slice(&0x0021u16.to_be_bytes());
            out.extend_from_slice(&this_idx.to_be_bytes());
            out.extend_from_slice(&super_idx.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());

            out.extend_from_slice(&(self.fields.len() as u16).to_be_bytes());
            for (i, (flags, _, _)) in self.fields.iter().enumerate() {
                let (n_idx, d_idx) = field_cp_indices[i];
                out.extend_from_slice(&flags.to_be_bytes());
                out.extend_from_slice(&n_idx.to_be_bytes());
                out.extend_from_slice(&d_idx.to_be_bytes());
                out.extend_from_slice(&0u16.to_be_bytes());
            }

            out.extend_from_slice(&(self.methods.len() as u16).to_be_bytes());
            for (i, m) in self.methods.iter().enumerate() {
                let (n_idx, d_idx) = method_cp_indices[i];
                out.extend_from_slice(&m.access_flags.to_be_bytes());
                out.extend_from_slice(&n_idx.to_be_bytes());
                out.extend_from_slice(&d_idx.to_be_bytes());
                out.extend_from_slice(&1u16.to_be_bytes());

                let has_lnt = !m.line_numbers.is_empty();
                let lnt_attr_len = 2 + m.line_numbers.len() * 4;
                let exc_bytes = m.exception_table.len() * 8;
                let code_attr_len = 2
                    + 2
                    + 4
                    + m.code.len()
                    + 2
                    + exc_bytes
                    + 2
                    + if has_lnt { 6 + lnt_attr_len } else { 0 };

                out.extend_from_slice(&code_attr_name.to_be_bytes());
                out.extend_from_slice(&(code_attr_len as u32).to_be_bytes());
                out.extend_from_slice(&m.max_stack.to_be_bytes());
                out.extend_from_slice(&m.max_locals.to_be_bytes());
                out.extend_from_slice(&(m.code.len() as u32).to_be_bytes());
                out.extend_from_slice(&m.code);
                out.extend_from_slice(&(m.exception_table.len() as u16).to_be_bytes());
                for &(start_pc, end_pc, handler_pc, catch_type) in &m.exception_table {
                    out.extend_from_slice(&start_pc.to_be_bytes());
                    out.extend_from_slice(&end_pc.to_be_bytes());
                    out.extend_from_slice(&handler_pc.to_be_bytes());
                    out.extend_from_slice(&catch_type.unwrap_or(0).to_be_bytes());
                }
                out.extend_from_slice(&(u16::from(has_lnt)).to_be_bytes());
                if has_lnt {
                    out.extend_from_slice(&lnt_attr_name.to_be_bytes());
                    out.extend_from_slice(&(lnt_attr_len as u32).to_be_bytes());
                    out.extend_from_slice(&(m.line_numbers.len() as u16).to_be_bytes());
                    for &(pc, line) in &m.line_numbers {
                        out.extend_from_slice(&pc.to_be_bytes());
                        out.extend_from_slice(&line.to_be_bytes());
                    }
                }
            }

            let class_attrs =
                u16::from(bsm_attr_name.is_some()) + u16::from(nest_host_attr.is_some());
            out.extend_from_slice(&class_attrs.to_be_bytes());
            if let Some(bsm_attr_name) = bsm_attr_name {
                let bsm_len: usize = 2
                    + self
                        .bootstrap_methods
                        .iter()
                        .map(|(_, args)| 4 + args.len() * 2)
                        .sum::<usize>();
                out.extend_from_slice(&bsm_attr_name.to_be_bytes());
                out.extend_from_slice(&(bsm_len as u32).to_be_bytes());
                out.extend_from_slice(&(self.bootstrap_methods.len() as u16).to_be_bytes());
                for (mref, args) in &self.bootstrap_methods {
                    out.extend_from_slice(&mref.to_be_bytes());
                    out.extend_from_slice(&(args.len() as u16).to_be_bytes());
                    for arg in args {
                        out.extend_from_slice(&arg.to_be_bytes());
                    }
                }
            }
            if let Some((nh_name_idx, nh_host_idx)) = nest_host_attr {
                out.extend_from_slice(&nh_name_idx.to_be_bytes());
                out.extend_from_slice(&2u32.to_be_bytes());
                out.extend_from_slice(&nh_host_idx.to_be_bytes());
            }
            out
        }
    }

    fn u16_be(v: u16) -> [u8; 2] {
        v.to_be_bytes()
    }

    // -----------------------------------------------------------------------
    // 1. MissingVolatileSpinLoop tests
    // -----------------------------------------------------------------------

    #[test]
    fn spin_loop_positive_and_negative_cases() {
        // Positive: non-volatile field polled in spin loop
        let mut b = MiniClassBuilder::new("com/example/SpinBad", "java/lang/Object");
        b.add_field(0x0002, "ready", "Z");
        let f_ready = b.fieldref("com/example/SpinBad", "ready", "Z");
        // 0: aload_0; 1: getfield ready; 4: ifeq -4 (-> 0); 7: return
        let mut spin_code = vec![OP_ALOAD_0, OP_GETFIELD];
        spin_code.extend_from_slice(&u16_be(f_ready));
        spin_code.push(OP_IFEQ);
        spin_code.extend_from_slice(&(-4i16).to_be_bytes());
        spin_code.push(OP_RETURN);
        b.add_method(0x0001, "await", "()V".into(), 2, 1, spin_code, vec![(0, 10)]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let findings = run_concurrency_detectors(&[cv]).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, ConcurrencyBugKind::MissingVolatileSpinLoop);

        // Negative 1: ACC_VOLATILE field -> 0 findings
        let mut bv = MiniClassBuilder::new("com/example/SpinGoodVol", "java/lang/Object");
        bv.add_field(0x0002 | ACC_VOLATILE, "ready", "Z");
        let fv_ready = bv.fieldref("com/example/SpinGoodVol", "ready", "Z");
        let mut spin_v = vec![OP_ALOAD_0, OP_GETFIELD];
        spin_v.extend_from_slice(&u16_be(fv_ready));
        spin_v.push(OP_IFEQ);
        spin_v.extend_from_slice(&(-4i16).to_be_bytes());
        spin_v.push(OP_RETURN);
        bv.add_method(0x0001, "await", "()V".into(), 2, 1, spin_v, vec![(0, 10)]);
        let bytes_v = bv.build();
        let cv_v = parse_class(&bytes_v).unwrap();
        assert!(run_concurrency_detectors(&[cv_v]).unwrap().is_empty());

        // Negative 2: MONITORENTER inside loop -> 0 findings
        let mut bm = MiniClassBuilder::new("com/example/SpinGoodMon", "java/lang/Object");
        bm.add_field(0x0002, "ready", "Z");
        let fm_ready = bm.fieldref("com/example/SpinGoodMon", "ready", "Z");
        // 0: aload_0; 1: monitorenter; 2: aload_0; 3: getfield; 6: aload_0; 7: monitorexit; 8: ifeq -8 (->0); 11: return
        let mut spin_m = vec![
            OP_ALOAD_0,
            OP_MONITORENTER,
            OP_ALOAD_0,
            OP_GETFIELD,
        ];
        spin_m.extend_from_slice(&u16_be(fm_ready));
        spin_m.extend_from_slice(&[OP_ALOAD_0, OP_MONITOREXIT, OP_IFEQ]);
        spin_m.extend_from_slice(&(-8i16).to_be_bytes());
        spin_m.push(OP_RETURN);
        bm.add_method(0x0001, "await", "()V".into(), 2, 1, spin_m, vec![(0, 10)]);
        let bytes_m = bm.build();
        let cv_m = parse_class(&bytes_m).unwrap();
        assert!(run_concurrency_detectors(&[cv_m]).unwrap().is_empty());
    }

    // -----------------------------------------------------------------------
    // 2. BrokenDoubleCheckedLocking tests
    // -----------------------------------------------------------------------

    #[test]
    fn broken_dcl_positive_and_volatile_negative() {
        fn build_dcl_class(field_flags: u16) -> Vec<u8> {
            let mut b = MiniClassBuilder::new("com/example/Dcl", "java/lang/Object");
            b.add_field(field_flags, "inst", "Ljava/lang/Object;");
            let f_inst = b.fieldref("com/example/Dcl", "inst", "Ljava/lang/Object;");
            let m_obj_init = b.methodref("java/lang/Object", "<init>", "()V");
            // 0: aload_0 (1)
            // 1: getfield inst (3)
            // 4: ifnonnull +29 (-> 33) (3)
            // 7: aload_0 (1)
            // 8: monitorenter (1)
            // 9: aload_0 (1)
            // 10: getfield inst (3)
            // 13: ifnonnull +15 (-> 28) (3)
            // 16: aload_0 (1)
            // 17: new Object (3)
            // 20: dup (1)
            // 21: invokespecial <init> (3)
            // 24: putfield inst (3)
            // 27: nop (1) -> wait: 24+3 = 27!
            // 27: aload_0 (1)
            // 28: monitorexit (1)
            // 29: aload_0 (1)
            // 30: getfield inst (3)
            // 33: areturn (1)
            // Adjust branch offsets: 4 -> 29 (+25), 13 -> 27 (+14)
            let obj_cls = b.class("java/lang/Object");
            let mut code = vec![OP_ALOAD_0, OP_GETFIELD];
            code.extend_from_slice(&u16_be(f_inst));
            code.push(OP_IFNONNULL);
            code.extend_from_slice(&25i16.to_be_bytes()); // 4 + 25 = 29
            code.extend_from_slice(&[OP_ALOAD_0, OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
            code.extend_from_slice(&u16_be(f_inst));
            code.push(OP_IFNONNULL);
            code.extend_from_slice(&14i16.to_be_bytes()); // 13 + 14 = 27
            code.extend_from_slice(&[OP_ALOAD_0, OP_NEW]);
            code.extend_from_slice(&u16_be(obj_cls));
            code.extend_from_slice(&[OP_DUP, OP_INVOKESPECIAL]);
            code.extend_from_slice(&u16_be(m_obj_init));
            code.push(OP_PUTFIELD);
            code.extend_from_slice(&u16_be(f_inst));
            code.extend_from_slice(&[OP_ALOAD_0, OP_MONITOREXIT, OP_ALOAD_0, OP_GETFIELD]);
            code.extend_from_slice(&u16_be(f_inst));
            code.push(0xB0); // ARETURN
            b.add_method(
                0x0001,
                "get",
                "()Ljava/lang/Object;".into(),
                3,
                1,
                code,
                vec![(0, 12)],
            );
            b.build()
        }

        let bad_bytes = build_dcl_class(0x0002);
        let bad_cv = parse_class(&bad_bytes).unwrap();
        let findings = run_concurrency_detectors(&[bad_cv]).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(
            findings[0].kind,
            ConcurrencyBugKind::BrokenDoubleCheckedLocking
        );

        let good_bytes = build_dcl_class(0x0002 | ACC_VOLATILE);
        let good_cv = parse_class(&good_bytes).unwrap();
        assert!(run_concurrency_detectors(&[good_cv]).unwrap().is_empty());
    }

    // -----------------------------------------------------------------------
    // 3. UnsynchronizedCheckThenAct tests (field + map, positive + negative)
    // -----------------------------------------------------------------------

    #[test]
    fn unsynchronized_cta_field_and_map_positive_and_negative() {
        // Field CTA: `if (initialized) return; initialized = true;` in initOnce(). Reported (high)
        // only when the class also accesses the field under a lock (synchronized reset()).
        // Before PREEMPT F-02 the no-evidence variant was reported too; that encoded a false
        // positive (nothing says the object is shared), so it is now a negative case.
        fn build_field_cta(cls: &str, with_locked_reset: bool) -> Vec<u8> {
            let mut bf = MiniClassBuilder::new(cls, "java/lang/Object");
            bf.add_field(0x0002, "initialized", "Z");
            let f_init = bf.fieldref(cls, "initialized", "Z");
            // 0: aload_0; 1: getfield; 4: ifne +8 (-> 12); 7: aload_0; 8: iconst_1; 9: putfield; 12: return
            let mut f_code = vec![OP_ALOAD_0, OP_GETFIELD];
            f_code.extend_from_slice(&u16_be(f_init));
            f_code.push(OP_IFNE);
            f_code.extend_from_slice(&8i16.to_be_bytes()); // 4 + 8 = 12
            f_code.extend_from_slice(&[OP_ALOAD_0, 0x04, OP_PUTFIELD]);
            f_code.extend_from_slice(&u16_be(f_init));
            f_code.push(OP_RETURN);
            bf.add_method(0x0001, "initOnce", "()V".into(), 2, 1, f_code, vec![(0, 15)]);
            if with_locked_reset {
                let mut r_code = vec![OP_ALOAD_0, 0x03, OP_PUTFIELD];
                r_code.extend_from_slice(&u16_be(f_init));
                r_code.push(OP_RETURN);
                bf.add_method(
                    0x0001 | ACC_SYNCHRONIZED,
                    "reset",
                    "()V".into(),
                    2,
                    1,
                    r_code,
                    vec![(0, 16)],
                );
            }
            bf.build()
        }
        let bf_bytes = build_field_cta("com/example/FieldCta", true);
        let bf_cv = parse_class(&bf_bytes).unwrap();
        let f_res = run_concurrency_detectors(&[bf_cv]).unwrap();
        assert_eq!(f_res.len(), 1);
        assert_eq!(f_res[0].kind, ConcurrencyBugKind::UnsynchronizedCheckThenAct);
        assert_eq!(f_res[0].severity, "high");
        assert_eq!(f_res[0].method_name, "initOnce");

        let plain_bytes = build_field_cta("com/example/FieldCtaUnshared", false);
        let plain_cv = parse_class(&plain_bytes).unwrap();
        assert!(run_concurrency_detectors(&[plain_cv]).unwrap().is_empty());

        // Field CTA negative: ACC_SYNCHRONIZED method -> 0 findings
        let mut bf_sync = MiniClassBuilder::new("com/example/FieldCtaSync", "java/lang/Object");
        bf_sync.add_field(0x0002, "initialized", "Z");
        let f_init2 = bf_sync.fieldref("com/example/FieldCtaSync", "initialized", "Z");
        let mut f_code2 = vec![OP_ALOAD_0, OP_GETFIELD];
        f_code2.extend_from_slice(&u16_be(f_init2));
        f_code2.push(OP_IFNE);
        f_code2.extend_from_slice(&8i16.to_be_bytes());
        f_code2.extend_from_slice(&[OP_ALOAD_0, 0x04, OP_PUTFIELD]);
        f_code2.extend_from_slice(&u16_be(f_init2));
        f_code2.push(OP_RETURN);
        bf_sync.add_method(
            0x0001 | ACC_SYNCHRONIZED,
            "initOnce",
            "()V".into(),
            2,
            1,
            f_code2,
            vec![(0, 15)],
        );
        let bf_sync_bytes = bf_sync.build();
        let bf_sync_cv = parse_class(&bf_sync_bytes).unwrap();
        assert!(run_concurrency_detectors(&[bf_sync_cv]).unwrap().is_empty());

        // Map CTA: if (!map.containsKey(k)) map.put(k, v). Reported only when the field is a
        // java.util.concurrent collection; a plain Map field carries no evidence of sharing.
        fn build_map_cta(cls: &str, map_ty: &str) -> Vec<u8> {
            let field_desc = format!("L{map_ty};");
            let mut bm = MiniClassBuilder::new(cls, "java/lang/Object");
            bm.add_field(0x0002 | ACC_FINAL, "cache", &field_desc);
            let f_cache = bm.fieldref(cls, "cache", &field_desc);
            let m_ck = bm.iface_methodref(map_ty, "containsKey", "(Ljava/lang/Object;)Z");
            let m_put = bm.iface_methodref(
                map_ty,
                "put",
                "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
            );
            // 0: aload_0; 1: getfield cache; 4: aload_1; 5: invokeinterface containsKey (5) -> 10
            // 10: ifne +12 (-> 22); 13: aload_0; 14: getfield cache; 17: aload_1; 18: aload_2; 19: invokeinterface put (5) -> 24; 24: pop; 25: return
            let mut m_code = vec![OP_ALOAD_0, OP_GETFIELD];
            m_code.extend_from_slice(&u16_be(f_cache));
            m_code.extend_from_slice(&[OP_ALOAD_1, OP_INVOKEINTERFACE]);
            m_code.extend_from_slice(&u16_be(m_ck));
            m_code.extend_from_slice(&[2, 0, OP_IFNE]);
            m_code.extend_from_slice(&15i16.to_be_bytes()); // 10 + 15 = 25
            m_code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
            m_code.extend_from_slice(&u16_be(f_cache));
            m_code.extend_from_slice(&[OP_ALOAD_1, OP_ALOAD_2, OP_INVOKEINTERFACE]);
            m_code.extend_from_slice(&u16_be(m_put));
            m_code.extend_from_slice(&[3, 0, OP_POP, OP_RETURN]);
            bm.add_method(
                0x0001,
                "putIfMissing",
                "(Ljava/lang/Object;Ljava/lang/Object;)V".into(),
                3,
                3,
                m_code,
                vec![(0, 22)],
            );
            bm.build()
        }
        let bm_bytes = build_map_cta("com/example/MapCta", "java/util/concurrent/ConcurrentMap");
        let bm_cv = parse_class(&bm_bytes).unwrap();
        let m_res = run_concurrency_detectors(&[bm_cv]).unwrap();
        assert_eq!(m_res.len(), 1);
        assert_eq!(m_res[0].kind, ConcurrencyBugKind::UnsynchronizedCheckThenAct);

        let plain_map = build_map_cta("com/example/PlainMapCta", "java/util/Map");
        let plain_map_cv = parse_class(&plain_map).unwrap();
        assert!(run_concurrency_detectors(&[plain_map_cv]).unwrap().is_empty());

        // Map CTA negative: putIfAbsent without containsKey -> 0 findings
        let mut bma = MiniClassBuilder::new("com/example/MapAtomic", "java/lang/Object");
        bma.add_field(0x0002 | ACC_FINAL, "cache", "Ljava/util/Map;");
        let f_c2 = bma.fieldref("com/example/MapAtomic", "cache", "Ljava/util/Map;");
        let m_pia = bma.iface_methodref(
            "java/util/Map",
            "putIfAbsent",
            "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
        );
        let mut ma_code = vec![OP_ALOAD_0, OP_GETFIELD];
        ma_code.extend_from_slice(&u16_be(f_c2));
        ma_code.extend_from_slice(&[OP_ALOAD_1, OP_ALOAD_2, OP_INVOKEINTERFACE]);
        ma_code.extend_from_slice(&u16_be(m_pia));
        ma_code.extend_from_slice(&[3, 0, OP_POP, OP_RETURN]);
        bma.add_method(
            0x0001,
            "putSafe",
            "(Ljava/lang/Object;Ljava/lang/Object;)V".into(),
            3,
            3,
            ma_code,
            vec![(0, 30)],
        );
        let bma_bytes = bma.build();
        let bma_cv = parse_class(&bma_bytes).unwrap();
        assert!(run_concurrency_detectors(&[bma_cv]).unwrap().is_empty());
    }

    // -----------------------------------------------------------------------
    // 4. NonAtomicVolatileRmw tests
    // -----------------------------------------------------------------------

    #[test]
    fn volatile_rmw_positive_and_negative_cases() {
        // Positive: volatile int count; count++
        let mut b = MiniClassBuilder::new("com/example/VolCounter", "java/lang/Object");
        b.add_field(0x0002 | ACC_VOLATILE, "count", "I");
        let f_cnt = b.fieldref("com/example/VolCounter", "count", "I");
        // aload_0; dup; getfield count; iconst_1; iadd; putfield count; return
        let mut inc_code = vec![OP_ALOAD_0, OP_DUP, OP_GETFIELD];
        inc_code.extend_from_slice(&u16_be(f_cnt));
        inc_code.extend_from_slice(&[0x04, OP_IADD, OP_PUTFIELD]);
        inc_code.extend_from_slice(&u16_be(f_cnt));
        inc_code.push(OP_RETURN);
        b.add_method(0x0001, "inc", "()V".into(), 3, 1, inc_code, vec![(0, 10)]);
        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let findings = run_concurrency_detectors(&[cv]).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, ConcurrencyBugKind::NonAtomicVolatileRmw);

        // Negative 1: simple volatile write without read-modify -> 0 findings
        let mut bw = MiniClassBuilder::new("com/example/VolWrite", "java/lang/Object");
        bw.add_field(0x0002 | ACC_VOLATILE, "count", "I");
        let fw_cnt = bw.fieldref("com/example/VolWrite", "count", "I");
        let mut w_code = vec![OP_ALOAD_0, OP_ILOAD_1, OP_PUTFIELD];
        w_code.extend_from_slice(&u16_be(fw_cnt));
        w_code.push(OP_RETURN);
        bw.add_method(0x0001, "reset", "(I)V".into(), 2, 2, w_code, vec![(0, 15)]);
        let bytes_w = bw.build();
        let cv_w = parse_class(&bytes_w).unwrap();
        assert!(run_concurrency_detectors(&[cv_w]).unwrap().is_empty());

        // Negative 2: synchronized inc() -> 0 findings
        let mut bs = MiniClassBuilder::new("com/example/VolSync", "java/lang/Object");
        bs.add_field(0x0002 | ACC_VOLATILE, "count", "I");
        let fs_cnt = bs.fieldref("com/example/VolSync", "count", "I");
        let mut s_code = vec![OP_ALOAD_0, OP_DUP, OP_GETFIELD];
        s_code.extend_from_slice(&u16_be(fs_cnt));
        s_code.extend_from_slice(&[0x04, OP_IADD, OP_PUTFIELD]);
        s_code.extend_from_slice(&u16_be(fs_cnt));
        s_code.push(OP_RETURN);
        bs.add_method(
            0x0001 | ACC_SYNCHRONIZED,
            "inc",
            "()V".into(),
            3,
            1,
            s_code,
            vec![(0, 20)],
        );
        let bytes_s = bs.build();
        let cv_s = parse_class(&bytes_s).unwrap();
        assert!(run_concurrency_detectors(&[cv_s]).unwrap().is_empty());
    }

    // -----------------------------------------------------------------------
    // 5. LockAcquisitionOrderCycle (LAOG) tests
    // -----------------------------------------------------------------------

    #[test]
    fn laog_cycle_symmetric_self_type_and_clean_negatives() {
        // Positive 1: Cross-method cycle A -> B and B -> A
        let mut b = MiniClassBuilder::new("com/example/LockCycle", "java/lang/Object");
        b.add_field(0x0002 | ACC_FINAL, "lockA", "Ljava/lang/Object;");
        b.add_field(0x0002 | ACC_FINAL, "lockB", "Ljava/lang/Object;");
        let f_a = b.fieldref("com/example/LockCycle", "lockA", "Ljava/lang/Object;");
        let f_b = b.fieldref("com/example/LockCycle", "lockB", "Ljava/lang/Object;");

        let mut ab_code = vec![OP_ALOAD_0, OP_GETFIELD];
        ab_code.extend_from_slice(&u16_be(f_a));
        ab_code.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        ab_code.extend_from_slice(&u16_be(f_b));
        ab_code.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        ab_code.extend_from_slice(&u16_be(f_b));
        ab_code.extend_from_slice(&[OP_MONITOREXIT, OP_ALOAD_0, OP_GETFIELD]);
        ab_code.extend_from_slice(&u16_be(f_a));
        ab_code.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        b.add_method(0x0001, "ab", "()V".into(), 2, 1, ab_code, vec![(0, 10)]);

        let mut ba_code = vec![OP_ALOAD_0, OP_GETFIELD];
        ba_code.extend_from_slice(&u16_be(f_b));
        ba_code.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        ba_code.extend_from_slice(&u16_be(f_a));
        ba_code.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        ba_code.extend_from_slice(&u16_be(f_a));
        ba_code.extend_from_slice(&[OP_MONITOREXIT, OP_ALOAD_0, OP_GETFIELD]);
        ba_code.extend_from_slice(&u16_be(f_b));
        ba_code.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        b.add_method(0x0001, "ba", "()V".into(), 2, 1, ba_code, vec![(0, 20)]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let findings = run_concurrency_detectors(&[cv]).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(
            findings[0].kind,
            ConcurrencyBugKind::LockAcquisitionOrderCycle
        );

        // Positive 2: Symmetric self-type Account.transfer(Account other) without tiebreaker
        let mut ba = MiniClassBuilder::new("com/example/Account", "java/lang/Object");
        let transfer_code = vec![
            OP_ALOAD_1,
            OP_MONITORENTER,
            OP_ALOAD_1,
            OP_MONITOREXIT,
            OP_RETURN,
        ];
        ba.add_method(
            0x0001 | ACC_SYNCHRONIZED,
            "transfer",
            "(Lcom/example/Account;)V".into(),
            2,
            2,
            transfer_code,
            vec![(0, 30)],
        );
        let ba_bytes = ba.build();
        let ba_cv = parse_class(&ba_bytes).unwrap();
        let sym_findings = run_concurrency_detectors(&[ba_cv]).unwrap();
        assert_eq!(sym_findings.len(), 1);
        assert_eq!(
            sym_findings[0].kind,
            ConcurrencyBugKind::LockAcquisitionOrderCycle
        );

        // Negative 1: Account.transfer with System.identityHashCode tiebreaker ordering both arms -> 0 findings
        let mut ba_safe = MiniClassBuilder::new("com/example/SafeAccount", "java/lang/Object");
        let m_idhash = ba_safe.methodref(
            "java/lang/System",
            "identityHashCode",
            "(Ljava/lang/Object;)I",
        );
        let mut safe_code = vec![OP_ALOAD_0, OP_INVOKESTATIC];
        safe_code.extend_from_slice(&u16_be(m_idhash));
        safe_code.extend_from_slice(&[OP_ALOAD_1, OP_INVOKESTATIC]);
        safe_code.extend_from_slice(&u16_be(m_idhash));
        safe_code.push(OP_IF_ICMPGE);
        safe_code.extend_from_slice(&14i16.to_be_bytes()); // 8 + 14 = 22
        safe_code.extend_from_slice(&[
            OP_ALOAD_0,
            OP_MONITORENTER,
            OP_ALOAD_1,
            OP_MONITORENTER,
            OP_ALOAD_1,
            OP_MONITOREXIT,
            OP_ALOAD_0,
            OP_MONITOREXIT,
            OP_GOTO,
        ]);
        safe_code.extend_from_slice(&11i16.to_be_bytes()); // 19 + 11 = 30
        safe_code.extend_from_slice(&[
            OP_ALOAD_1,
            OP_MONITORENTER,
            OP_ALOAD_0,
            OP_MONITORENTER,
            OP_ALOAD_0,
            OP_MONITOREXIT,
            OP_ALOAD_1,
            OP_MONITOREXIT,
            OP_RETURN,
        ]);
        ba_safe.add_method(
            0x0001,
            "transfer",
            "(Lcom/example/SafeAccount;)V".into(),
            3,
            2,
            safe_code,
            vec![(0, 40)],
        );
        let ba_safe_bytes = ba_safe.build();
        let ba_safe_cv = parse_class(&ba_safe_bytes).unwrap();
        assert!(run_concurrency_detectors(&[ba_safe_cv]).unwrap().is_empty());

        // Negative 2: Consistent A -> B in both m1 and m2 -> 0 findings
        let mut bc = MiniClassBuilder::new("com/example/LockConsistent", "java/lang/Object");
        bc.add_field(0x0002 | ACC_FINAL, "lockA", "Ljava/lang/Object;");
        bc.add_field(0x0002 | ACC_FINAL, "lockB", "Ljava/lang/Object;");
        let fc_a = bc.fieldref("com/example/LockConsistent", "lockA", "Ljava/lang/Object;");
        let fc_b = bc.fieldref("com/example/LockConsistent", "lockB", "Ljava/lang/Object;");
        let mut c1 = vec![OP_ALOAD_0, OP_GETFIELD];
        c1.extend_from_slice(&u16_be(fc_a));
        c1.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        c1.extend_from_slice(&u16_be(fc_b));
        c1.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        c1.extend_from_slice(&u16_be(fc_b));
        c1.extend_from_slice(&[OP_MONITOREXIT, OP_ALOAD_0, OP_GETFIELD]);
        c1.extend_from_slice(&u16_be(fc_a));
        c1.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        bc.add_method(0x0001, "m1", "()V".into(), 2, 1, c1.clone(), vec![(0, 10)]);
        bc.add_method(0x0001, "m2", "()V".into(), 2, 1, c1, vec![(0, 20)]);
        let bc_bytes = bc.build();
        let bc_cv = parse_class(&bc_bytes).unwrap();
        assert!(run_concurrency_detectors(&[bc_cv]).unwrap().is_empty());
    }

    /// `Fan.a(Base b)`: `synchronized (L) { b.m(); }` where each of `impls` subclasses overrides
    /// `m()` as `synchronized (M) {}`; `Fan.b()`: `synchronized (M) { synchronized (L) {} }`.
    fn build_fan_classes(impls: usize) -> Vec<Vec<u8>> {
        const FAN: &str = "com/example/fan/Fan";
        const BASE: &str = "com/example/fan/Base";
        let obj = "Ljava/lang/Object;";
        let mut out = Vec::new();

        let mut base = MiniClassBuilder::new(BASE, "java/lang/Object");
        base.add_method(0x0001, "m", "()V".into(), 1, 1, vec![OP_RETURN], vec![]);
        out.push(base.build());

        for k in 0..impls {
            let mut im = MiniClassBuilder::new(&format!("com/example/fan/Impl{k}"), BASE);
            let f_m = im.fieldref(FAN, "M", obj);
            let mut code = vec![OP_GETSTATIC];
            code.extend_from_slice(&u16_be(f_m));
            code.push(OP_MONITORENTER);
            code.push(OP_GETSTATIC);
            code.extend_from_slice(&u16_be(f_m));
            code.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
            im.add_method(0x0001, "m", "()V".into(), 1, 1, code, vec![]);
            out.push(im.build());
        }

        let mut fan = MiniClassBuilder::new(FAN, "java/lang/Object");
        fan.add_field(0x0018, "L", obj);
        fan.add_field(0x0018, "M", obj);
        let f_l = fan.fieldref(FAN, "L", obj);
        let f_m = fan.fieldref(FAN, "M", obj);
        let m_m = fan.methodref(BASE, "m", "()V");
        let mut a = vec![OP_GETSTATIC];
        a.extend_from_slice(&u16_be(f_l));
        a.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_INVOKEVIRTUAL]);
        a.extend_from_slice(&u16_be(m_m));
        a.push(OP_GETSTATIC);
        a.extend_from_slice(&u16_be(f_l));
        a.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        fan.add_method(0x0009, "a", "(Lcom/example/fan/Base;)V".into(), 1, 1, a, vec![]);
        let mut b = Vec::new();
        for (f, op) in [(f_m, OP_MONITORENTER), (f_l, OP_MONITORENTER), (f_l, OP_MONITOREXIT), (f_m, OP_MONITOREXIT)] {
            b.push(OP_GETSTATIC);
            b.extend_from_slice(&u16_be(f));
            b.push(op);
        }
        b.push(OP_RETURN);
        fan.add_method(0x0009, "b", "()V".into(), 1, 0, b, vec![]);
        out.push(fan.build());
        out
    }

    #[test]
    fn laog_caps_megamorphic_call_sites_and_reports_budget_exhaustion() {
        let few = build_fan_classes(2);
        let few_cvs: Vec<_> = few.iter().map(|b| parse_class(b).unwrap()).collect();
        let findings = run_concurrency_detectors(&few_cvs).unwrap();
        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert_eq!(findings[0].kind, ConcurrencyBugKind::LockAcquisitionOrderCycle);

        // Past LAOG_MAX_CHA_FANOUT implementations the virtual call is not expanded.
        let many = build_fan_classes(LAOG_MAX_CHA_FANOUT + 1);
        let many_cvs: Vec<_> = many.iter().map(|b| parse_class(b).unwrap()).collect();
        assert!(run_concurrency_detectors(&many_cvs).unwrap().is_empty());

        // A tiny work budget degrades gracefully with a note instead of running unbounded.
        let tiny = LaogBudgets {
            propagation: 1,
            ..LAOG_DEFAULT_BUDGETS
        };
        let (_, notes) = run_detectors_with_budgets(&few_cvs, tiny).unwrap();
        assert!(
            notes.iter().any(|n| n.contains("propagation stopped")),
            "{notes:?}"
        );
        let tiny = LaogBudgets {
            cycle_search: 1,
            ..LAOG_DEFAULT_BUDGETS
        };
        let (_, notes) = run_detectors_with_budgets(&few_cvs, tiny).unwrap();
        assert!(notes.iter().any(|n| n.contains("cycle enumeration stopped")), "{notes:?}");
        let (_, notes) = run_concurrency_detectors_with_notes(&few_cvs).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
    }

    #[test]
    fn j_stat_02_laog_resolves_inherited_superclass_and_default_interface_implementations() {
        use super::super::parser::test_builder::ClassBuilder;
        use super::super::parser::{ACC_INTERFACE, ACC_PUBLIC};

        // Case 1: Child0..Child11 extend Parent implements Task; only Parent declares run() acquiring M.
        // Deduplication ensures > LAOG_MAX_CHA_FANOUT subtypes sharing Parent.run() still expand!
        const TASK: &str = "com/example/inh/Task";
        const PARENT: &str = "com/example/inh/Parent";
        const CALLER: &str = "com/example/inh/Caller";
        let obj = "Ljava/lang/Object;";

        let mut class_bytes = Vec::new();

        let mut task = ClassBuilder::new(TASK);
        task.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        task.add_method(ACC_PUBLIC | ACC_ABSTRACT, "run", "()V", None);
        class_bytes.push(task.build());

        let mut parent = ClassBuilder::new(PARENT);
        parent.access_flags(ACC_PUBLIC);
        let p_m = parent.add_fieldref(CALLER, "M", obj);
        let mut p_code = vec![OP_GETSTATIC];
        p_code.extend_from_slice(&u16_be(p_m));
        p_code.push(OP_MONITORENTER);
        p_code.push(OP_GETSTATIC);
        p_code.extend_from_slice(&u16_be(p_m));
        p_code.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        parent.add_method(ACC_PUBLIC, "run", "()V", Some(p_code));
        class_bytes.push(parent.build());

        for k in 0..12 {
            let mut child = ClassBuilder::new(&format!("com/example/inh/Child{k}"));
            child
                .access_flags(ACC_PUBLIC)
                .super_class(Some(PARENT))
                .add_interface(TASK);
            class_bytes.push(child.build());
        }

        let mut caller = ClassBuilder::new(CALLER);
        caller.access_flags(ACC_PUBLIC);
        caller.add_field(ACC_PUBLIC | ACC_STATIC, "L", obj);
        caller.add_field(ACC_PUBLIC | ACC_STATIC, "M", obj);
        let f_l = caller.add_fieldref(CALLER, "L", obj);
        let f_m = caller.add_fieldref(CALLER, "M", obj);
        let task_run = caller.add_interface_methodref(TASK, "run", "()V");
        let mut a_code = vec![OP_GETSTATIC];
        a_code.extend_from_slice(&u16_be(f_l));
        a_code.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_INVOKEINTERFACE]);
        a_code.extend_from_slice(&u16_be(task_run));
        a_code.extend_from_slice(&[1, 0, OP_GETSTATIC]);
        a_code.extend_from_slice(&u16_be(f_l));
        a_code.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "a",
            "(Lcom/example/inh/Task;)V",
            Some(a_code),
        );
        let mut b_code = Vec::new();
        for (f, op) in [
            (f_m, OP_MONITORENTER),
            (f_l, OP_MONITORENTER),
            (f_l, OP_MONITOREXIT),
            (f_m, OP_MONITOREXIT),
        ] {
            b_code.push(OP_GETSTATIC);
            b_code.extend_from_slice(&u16_be(f));
            b_code.push(op);
        }
        b_code.push(OP_RETURN);
        caller.add_method(ACC_PUBLIC | ACC_STATIC, "b", "()V", Some(b_code));
        class_bytes.push(caller.build());

        let cvs: Vec<_> = class_bytes.iter().map(|b| parse_class(b).unwrap()).collect();
        let findings = run_concurrency_detectors(&cvs).unwrap();
        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert_eq!(findings[0].kind, ConcurrencyBugKind::LockAcquisitionOrderCycle);

        // Case 2: DefaultTask (default run() acquires M) <- SubTask <- Impl; invoked via SubTask.
        const DEF_TASK: &str = "com/example/def/DefaultTask";
        const SUB_TASK: &str = "com/example/def/SubTask";
        const IMPL: &str = "com/example/def/Impl";
        const DEF_CALLER: &str = "com/example/def/DefCaller";

        let mut def_task = ClassBuilder::new(DEF_TASK);
        def_task.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        let dt_m = def_task.add_fieldref(DEF_CALLER, "M", obj);
        let mut dt_code = vec![OP_GETSTATIC];
        dt_code.extend_from_slice(&u16_be(dt_m));
        dt_code.push(OP_MONITORENTER);
        dt_code.push(OP_GETSTATIC);
        dt_code.extend_from_slice(&u16_be(dt_m));
        dt_code.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        def_task.add_method(ACC_PUBLIC, "run", "()V", Some(dt_code));

        let mut sub_task = ClassBuilder::new(SUB_TASK);
        sub_task
            .access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT)
            .add_interface(DEF_TASK);

        let mut imp = ClassBuilder::new(IMPL);
        imp.access_flags(ACC_PUBLIC).add_interface(SUB_TASK);

        let mut d_caller = ClassBuilder::new(DEF_CALLER);
        d_caller.access_flags(ACC_PUBLIC);
        d_caller.add_field(ACC_PUBLIC | ACC_STATIC, "L", obj);
        d_caller.add_field(ACC_PUBLIC | ACC_STATIC, "M", obj);
        let df_l = d_caller.add_fieldref(DEF_CALLER, "L", obj);
        let df_m = d_caller.add_fieldref(DEF_CALLER, "M", obj);
        let sub_run = d_caller.add_interface_methodref(SUB_TASK, "run", "()V");
        let mut da_code = vec![OP_GETSTATIC];
        da_code.extend_from_slice(&u16_be(df_l));
        da_code.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_INVOKEINTERFACE]);
        da_code.extend_from_slice(&u16_be(sub_run));
        da_code.extend_from_slice(&[1, 0, OP_GETSTATIC]);
        da_code.extend_from_slice(&u16_be(df_l));
        da_code.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        d_caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "a",
            "(Lcom/example/def/SubTask;)V",
            Some(da_code),
        );
        let mut db_code = Vec::new();
        for (f, op) in [
            (df_m, OP_MONITORENTER),
            (df_l, OP_MONITORENTER),
            (df_l, OP_MONITOREXIT),
            (df_m, OP_MONITOREXIT),
        ] {
            db_code.push(OP_GETSTATIC);
            db_code.extend_from_slice(&u16_be(f));
            db_code.push(op);
        }
        db_code.push(OP_RETURN);
        d_caller.add_method(ACC_PUBLIC | ACC_STATIC, "b", "()V", Some(db_code));

        let def_bytes = [
            def_task.build(),
            sub_task.build(),
            imp.build(),
            d_caller.build(),
        ];
        let def_cvs: Vec<_> = def_bytes.iter().map(|b| parse_class(b).unwrap()).collect();
        let def_findings = run_concurrency_detectors(&def_cvs).unwrap();
        assert_eq!(def_findings.len(), 1, "{def_findings:#?}");
        assert_eq!(
            def_findings[0].kind,
            ConcurrencyBugKind::LockAcquisitionOrderCycle
        );
    }

    #[test]
    fn invokedynamic_uses_callsite_descriptor_without_stack_underflow() {
        let mut b = MiniClassBuilder::new("com/example/IndyTest", "java/lang/Object");
        b.add_field(0x0002 | ACC_FINAL, "lockA", "Ljava/lang/Object;");
        b.add_field(0x0002 | ACC_FINAL, "lockB", "Ljava/lang/Object;");
        b.add_field(0x0002 | ACC_VOLATILE, "count", "I");
        let f_a = b.fieldref("com/example/IndyTest", "lockA", "Ljava/lang/Object;");
        let f_b = b.fieldref("com/example/IndyTest", "lockB", "Ljava/lang/Object;");
        let f_cnt = b.fieldref("com/example/IndyTest", "count", "I");

        let meta_mh = b.method_handle(
            6,
            "java/lang/invoke/LambdaMetafactory",
            "metafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;",
        );
        let mt_void = b.method_type("()V");
        let work_mh = b.method_handle(5, "com/example/IndyTest", "work", "()V");
        let bsm_this = b.bootstrap_method(meta_mh, vec![mt_void, work_mh, mt_void]);
        let indy_this = b.invoke_dynamic(
            bsm_this,
            "run",
            "(Lcom/example/IndyTest;)Ljava/lang/Runnable;",
        );

        let mt_int_void = b.method_type("(I)V");
        let helper_mh = b.method_handle(6, "com/example/IndyTest", "staticHelper", "(I)V");
        let bsm_noncap = b.bootstrap_method(meta_mh, vec![mt_int_void, helper_mh, mt_int_void]);
        let indy_noncap = b.invoke_dynamic(
            bsm_noncap,
            "accept",
            "()Ljava/util/function/IntConsumer;",
        );

        let concat_mh = b.method_handle(
            6,
            "java/lang/invoke/StringConcatFactory",
            "makeConcatWithConstants",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/invoke/CallSite;",
        );
        let bsm_concat = b.bootstrap_method(concat_mh, vec![]);
        let indy_concat = b.invoke_dynamic(
            bsm_concat,
            "makeConcatWithConstants",
            "(Ljava/lang/String;)Ljava/lang/String;",
        );

        let mut work_code = vec![OP_ALOAD_0, OP_DUP, OP_GETFIELD];
        work_code.extend_from_slice(&u16_be(f_cnt));
        work_code.extend_from_slice(&[0x04, OP_IADD, OP_PUTFIELD]);
        work_code.extend_from_slice(&u16_be(f_cnt));
        work_code.push(OP_RETURN);
        b.add_method(ACC_PRIVATE, "work", "()V".into(), 3, 1, work_code, vec![]);
        b.add_method(
            0x0001 | ACC_STATIC,
            "staticHelper",
            "(I)V".into(),
            1,
            1,
            vec![OP_RETURN],
            vec![],
        );

        let mut test_code = vec![OP_ALOAD_0, OP_GETFIELD];
        test_code.extend_from_slice(&u16_be(f_a));
        test_code.push(OP_INVOKEDYNAMIC);
        test_code.extend_from_slice(&u16_be(indy_noncap));
        test_code.extend_from_slice(&[0, 0, OP_POP, OP_ALOAD_0, OP_INVOKEDYNAMIC]);
        test_code.extend_from_slice(&u16_be(indy_this));
        test_code.extend_from_slice(&[0, 0, OP_POP, OP_ALOAD_1, OP_INVOKEDYNAMIC]);
        test_code.extend_from_slice(&u16_be(indy_concat));
        test_code.extend_from_slice(&[0, 0, OP_POP, OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        test_code.extend_from_slice(&u16_be(f_b));
        test_code.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        test_code.extend_from_slice(&u16_be(f_b));
        test_code.extend_from_slice(&[OP_MONITOREXIT, OP_ALOAD_0, OP_GETFIELD]);
        test_code.extend_from_slice(&u16_be(f_a));
        test_code.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        b.add_method(
            0x0001,
            "test",
            "(Ljava/lang/String;)V".into(),
            4,
            2,
            test_code,
            vec![],
        );

        let mut caller_code = vec![OP_ALOAD_0, OP_INVOKEDYNAMIC];
        caller_code.extend_from_slice(&u16_be(indy_this));
        caller_code.extend_from_slice(&[0, 0, OP_POP, OP_RETURN]);
        b.add_method(
            0x0001 | ACC_SYNCHRONIZED,
            "syncedCaller",
            "()V".into(),
            2,
            1,
            caller_code,
            vec![],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let classes = [cv];
        let prog = ProgramIndex::build(&classes);
        let test_method = classes[0]
            .methods
            .iter()
            .find(|m| m.name == "test")
            .unwrap();
        let am = analyze_method_for_detectors(
            &prog,
            &classes[0],
            test_method,
            test_method.code.as_ref().unwrap(),
        )
        .unwrap();
        assert_eq!(am.lock_acquires.len(), 2);
        assert_eq!(
            am.lock_acquires[0].lock,
            LockId::Field("com/example/IndyTest".into(), "lockA".into(), "Ljava/lang/Object;".into())
        );
        assert_eq!(
            am.lock_acquires[1].lock,
            LockId::Field("com/example/IndyTest".into(), "lockB".into(), "Ljava/lang/Object;".into())
        );
        assert_eq!(
            am.lock_acquires[1].held_before,
            vec![LockId::Field(
                "com/example/IndyTest".into(),
                "lockA".into(),
                "Ljava/lang/Object;".into()
            )]
        );

        let findings = run_concurrency_detectors(&classes).unwrap();
        assert!(
            findings
                .iter()
                .any(|f| f.kind == ConcurrencyBugKind::NonAtomicVolatileRmw && f.method_name == "work"),
            "this::work targeted by invokedynamic must not inherit caller lock: {findings:#?}"
        );
    }

    #[test]
    fn dup2_x2_handles_form2_and_form3_without_dropping_stack_items() {
        let mut b = MiniClassBuilder::new("com/example/Dup2Test", "java/lang/Object");
        b.add_field(0x0002 | ACC_FINAL, "lockA", "Ljava/lang/Object;");
        let f_a = b.fieldref("com/example/Dup2Test", "lockA", "Ljava/lang/Object;");

        // Form 2: v1=cat2 (lconst_0), v2=cat1 (iconst_1), v3=cat1 (lockA)
        let mut form2_code = vec![OP_ALOAD_0, OP_GETFIELD];
        form2_code.extend_from_slice(&u16_be(f_a));
        form2_code.extend_from_slice(&[
            0x04,
            0x09,
            OP_DUP2_X2,
            0x40,
            OP_POP,
            OP_MONITORENTER,
            0x40,
            OP_ALOAD_0,
            OP_GETFIELD,
        ]);
        form2_code.extend_from_slice(&u16_be(f_a));
        form2_code.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        b.add_method(0x0001, "form2", "()V".into(), 5, 3, form2_code, vec![]);

        // Form 3: v1=cat1 (iconst_1), v2=cat1 (lockA), v3=cat2 (lconst_0)
        let mut form3_code = vec![0x09, OP_ALOAD_0, OP_GETFIELD];
        form3_code.extend_from_slice(&u16_be(f_a));
        form3_code.extend_from_slice(&[
            0x04,
            OP_DUP2_X2,
            OP_POP,
            OP_MONITORENTER,
            OP_POP2,
            OP_POP,
            OP_MONITORENTER,
            OP_ALOAD_0,
            OP_GETFIELD,
        ]);
        form3_code.extend_from_slice(&u16_be(f_a));
        form3_code.extend_from_slice(&[OP_MONITOREXIT, OP_ALOAD_0, OP_GETFIELD]);
        form3_code.extend_from_slice(&u16_be(f_a));
        form3_code.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        b.add_method(0x0001, "form3", "()V".into(), 6, 1, form3_code, vec![]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let classes = [cv];
        let prog = ProgramIndex::build(&classes);
        let expected = LockId::Field(
            "com/example/Dup2Test".into(),
            "lockA".into(),
            "Ljava/lang/Object;".into(),
        );

        let m2 = classes[0].methods.iter().find(|m| m.name == "form2").unwrap();
        let am2 =
            analyze_method_for_detectors(&prog, &classes[0], m2, m2.code.as_ref().unwrap()).unwrap();
        assert_eq!(am2.lock_acquires.len(), 1);
        assert_eq!(am2.lock_acquires[0].lock, expected);

        let m3 = classes[0].methods.iter().find(|m| m.name == "form3").unwrap();
        let am3 =
            analyze_method_for_detectors(&prog, &classes[0], m3, m3.code.as_ref().unwrap()).unwrap();
        assert_eq!(am3.lock_acquires.len(), 2);
        assert_eq!(am3.lock_acquires[0].lock, expected);
        assert_eq!(am3.lock_acquires[1].lock, expected);
    }

    #[test]
    fn checkcast_preserves_val_origin_for_lock_identity() {
        let mut b = MiniClassBuilder::new("com/example/CastLock", "java/lang/Object");
        b.add_field(0x0002 | ACC_FINAL, "lockA", "Ljava/lang/Object;");
        b.add_field(0x0002 | ACC_FINAL, "lockB", "Ljava/lang/Object;");
        let f_a = b.fieldref("com/example/CastLock", "lockA", "Ljava/lang/Object;");
        let f_b = b.fieldref("com/example/CastLock", "lockB", "Ljava/lang/Object;");
        let obj_cls = b.class("java/lang/Object");

        let mut ab = vec![OP_ALOAD_0, OP_GETFIELD];
        ab.extend_from_slice(&u16_be(f_a));
        ab.push(OP_CHECKCAST);
        ab.extend_from_slice(&u16_be(obj_cls));
        ab.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        ab.extend_from_slice(&u16_be(f_b));
        ab.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        ab.extend_from_slice(&u16_be(f_b));
        ab.extend_from_slice(&[OP_MONITOREXIT, OP_ALOAD_0, OP_GETFIELD]);
        ab.extend_from_slice(&u16_be(f_a));
        ab.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        b.add_method(0x0001, "ab", "()V".into(), 2, 1, ab, vec![]);

        let mut ba = vec![OP_ALOAD_0, OP_GETFIELD];
        ba.extend_from_slice(&u16_be(f_b));
        ba.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        ba.extend_from_slice(&u16_be(f_a));
        ba.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        ba.extend_from_slice(&u16_be(f_a));
        ba.extend_from_slice(&[OP_MONITOREXIT, OP_ALOAD_0, OP_GETFIELD]);
        ba.extend_from_slice(&u16_be(f_b));
        ba.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        b.add_method(0x0001, "ba", "()V".into(), 2, 1, ba, vec![]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let findings = run_concurrency_detectors(&[cv]).unwrap();
        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert_eq!(findings[0].kind, ConcurrencyBugKind::LockAcquisitionOrderCycle);
    }

    #[test]
    fn exception_handler_catch_block_is_analyzed_for_concurrency_bugs() {
        let mut b = MiniClassBuilder::new("com/example/CatchBug", "java/lang/Object");
        b.add_field(0x0002 | ACC_FINAL, "lockA", "Ljava/lang/Object;");
        b.add_field(0x0002 | ACC_FINAL, "lockB", "Ljava/lang/Object;");
        let f_a = b.fieldref("com/example/CatchBug", "lockA", "Ljava/lang/Object;");
        let f_b = b.fieldref("com/example/CatchBug", "lockB", "Ljava/lang/Object;");

        // 0: aload_0; 1: getfield lockA; 4: monitorenter
        // 5: aload_0; 6: pop; 7: goto +14 (-> 21) [try 5..10]
        // 10: astore_1 (0x4C) [handler 10]; 11: aload_0; 12: getfield lockB; 15: monitorenter
        // 16: aload_0; 17: getfield lockB; 20: monitorexit
        // 21: aload_0; 22: getfield lockA; 25: monitorexit; 26: return
        let mut ab = vec![OP_ALOAD_0, OP_GETFIELD];
        ab.extend_from_slice(&u16_be(f_a));
        ab.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_POP, OP_GOTO]);
        ab.extend_from_slice(&14i16.to_be_bytes());
        ab.extend_from_slice(&[0x4C, OP_ALOAD_0, OP_GETFIELD]);
        ab.extend_from_slice(&u16_be(f_b));
        ab.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        ab.extend_from_slice(&u16_be(f_b));
        ab.extend_from_slice(&[OP_MONITOREXIT, OP_ALOAD_0, OP_GETFIELD]);
        ab.extend_from_slice(&u16_be(f_a));
        ab.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        b.add_method_with_exc(
            0x0001,
            "inCatch",
            "()V".into(),
            2,
            2,
            ab,
            vec![(5, 10, 10, None)],
            vec![],
        );

        let mut ba = vec![OP_ALOAD_0, OP_GETFIELD];
        ba.extend_from_slice(&u16_be(f_b));
        ba.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        ba.extend_from_slice(&u16_be(f_a));
        ba.extend_from_slice(&[OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        ba.extend_from_slice(&u16_be(f_a));
        ba.extend_from_slice(&[OP_MONITOREXIT, OP_ALOAD_0, OP_GETFIELD]);
        ba.extend_from_slice(&u16_be(f_b));
        ba.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        b.add_method(0x0001, "ba", "()V".into(), 2, 1, ba, vec![]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let findings = run_concurrency_detectors(&[cv]).unwrap();
        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert_eq!(findings[0].kind, ConcurrencyBugKind::LockAcquisitionOrderCycle);
    }

    #[test]
    fn run_concurrency_detectors_with_summary_skips_effectively_final_spin_field() {
        let mut b = MiniClassBuilder::new("com/example/SummarySpin", "java/lang/Object");
        b.add_field(0x0002, "ready", "Z");
        b.add_field(0x0002, "liveFlag", "Z");
        let f_ready = b.fieldref("com/example/SummarySpin", "ready", "Z");
        let f_live = b.fieldref("com/example/SummarySpin", "liveFlag", "Z");
        let m_is_ready = b.methodref("com/example/SummarySpin", "isReady", "()Z");

        let mut getter = vec![OP_ALOAD_0, OP_GETFIELD];
        getter.extend_from_slice(&u16_be(f_live));
        getter.push(OP_IRETURN);
        b.add_method(0x0001, "isReady", "()Z".into(), 1, 1, getter, vec![]);

        let mut spin_ef = vec![OP_ALOAD_0, OP_GETFIELD];
        spin_ef.extend_from_slice(&u16_be(f_ready));
        spin_ef.push(OP_IFEQ);
        spin_ef.extend_from_slice(&(-4i16).to_be_bytes());
        spin_ef.push(OP_RETURN);
        b.add_method(0x0001, "awaitEf", "()V".into(), 2, 1, spin_ef, vec![]);

        let mut spin_helper = vec![OP_ALOAD_0, OP_INVOKEVIRTUAL];
        spin_helper.extend_from_slice(&u16_be(m_is_ready));
        spin_helper.extend_from_slice(&[OP_POP, OP_ALOAD_0, OP_GETFIELD]);
        spin_helper.extend_from_slice(&u16_be(f_live));
        spin_helper.push(OP_IFEQ);
        spin_helper.extend_from_slice(&(-9i16).to_be_bytes());
        spin_helper.push(OP_RETURN);
        b.add_method(
            0x0001,
            "awaitWithHelper",
            "()V".into(),
            2,
            1,
            spin_helper,
            vec![],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let classes = [cv];

        let (without_summary, _) = run_concurrency_detectors_with_summary(&classes, None).unwrap();
        assert_eq!(without_summary.len(), 1, "{without_summary:#?}");
        assert_eq!(without_summary[0].method_name, "awaitEf");

        let summary = super::super::cha_summary::ClasspathSummary {
            version: super::super::cha_summary::SUMMARY_VERSION,
            classpath_fingerprint: [0u8; 32],
            methods: vec![super::super::cha_summary::MethodSummaryEntry {
                class_name: "com/example/SummarySpin".into(),
                method_name: "isReady".into(),
                descriptor: "()Z".into(),
                flags: super::super::cha_summary::FLAG_READS_SHARED,
            }],
            effectively_final_fields: vec![super::super::cha_summary::EffectivelyFinalField {
                owner: "com/example/SummarySpin".into(),
                name: "ready".into(),
                descriptor: "Z".into(),
                ef_flags: super::super::cha_summary::EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED,
            }],
        };

        let (with_summary, _) =
            run_concurrency_detectors_with_summary(&classes, Some(&summary)).unwrap();
        assert_eq!(with_summary.len(), 1, "{with_summary:#?}");
        assert_eq!(with_summary[0].kind, ConcurrencyBugKind::MissingVolatileSpinLoop);
        assert_eq!(with_summary[0].method_name, "awaitWithHelper");
    }

    #[test]
    fn det06_tiebreaker_control_dependence() {
        // Positive 1: unrelated `if (this.balance < amount) throw` must NOT suppress self-type deadlock.
        let mut b_guard = MiniClassBuilder::new("com/example/GuardAcct", "java/lang/Object");
        b_guard.add_field(0x0002, "balance", "I");
        let f_bal = b_guard.fieldref("com/example/GuardAcct", "balance", "I");
        let mut guard_code = vec![OP_ALOAD_0, OP_GETFIELD];
        guard_code.extend_from_slice(&u16_be(f_bal));
        guard_code.push(OP_ILOAD_2);
        guard_code.push(OP_IF_ICMPGE);
        guard_code.extend_from_slice(&5i16.to_be_bytes()); // 5 + 5 = 10
        guard_code.extend_from_slice(&[
            OP_ACONST_NULL,
            OP_ATHROW,
            OP_ALOAD_0,
            OP_MONITORENTER,
            OP_ALOAD_1,
            OP_MONITORENTER,
            OP_ALOAD_1,
            OP_MONITOREXIT,
            OP_ALOAD_0,
            OP_MONITOREXIT,
            OP_RETURN,
        ]);
        b_guard.add_method(
            0x0001,
            "transfer",
            "(Lcom/example/GuardAcct;I)V".into(),
            3,
            3,
            guard_code,
            vec![],
        );
        let guard_bytes = b_guard.build();
        let guard_cv = parse_class(&guard_bytes).unwrap();
        let guard_findings = run_concurrency_detectors(&[guard_cv]).unwrap();
        assert_eq!(guard_findings.len(), 1, "{guard_findings:#?}");
        assert_eq!(
            guard_findings[0].kind,
            ConcurrencyBugKind::LockAcquisitionOrderCycle
        );

        // Positive 2: early-return `if (identityHashCode(this) == identityHashCode(other)) return;`
        // does not order the two locks and must NOT suppress the deadlock.
        let mut b_early = MiniClassBuilder::new("com/example/EarlyRetAcct", "java/lang/Object");
        let m_idhash = b_early.methodref(
            "java/lang/System",
            "identityHashCode",
            "(Ljava/lang/Object;)I",
        );
        let mut early_code = vec![OP_ALOAD_0, OP_INVOKESTATIC];
        early_code.extend_from_slice(&u16_be(m_idhash));
        early_code.extend_from_slice(&[OP_ALOAD_1, OP_INVOKESTATIC]);
        early_code.extend_from_slice(&u16_be(m_idhash));
        early_code.push(OP_IF_ICMPEQ);
        early_code.extend_from_slice(&11i16.to_be_bytes()); // 8 + 11 = 19
        early_code.extend_from_slice(&[
            OP_ALOAD_0,
            OP_MONITORENTER,
            OP_ALOAD_1,
            OP_MONITORENTER,
            OP_ALOAD_1,
            OP_MONITOREXIT,
            OP_ALOAD_0,
            OP_MONITOREXIT,
            OP_RETURN,
        ]);
        b_early.add_method(
            0x0001,
            "transfer",
            "(Lcom/example/EarlyRetAcct;)V".into(),
            3,
            2,
            early_code,
            vec![],
        );
        let early_bytes = b_early.build();
        let early_cv = parse_class(&early_bytes).unwrap();
        let early_findings = run_concurrency_detectors(&[early_cv]).unwrap();
        assert_eq!(early_findings.len(), 1, "{early_findings:#?}");
        assert_eq!(
            early_findings[0].kind,
            ConcurrencyBugKind::LockAcquisitionOrderCycle
        );

        // Negative 1: `if (this.id < other.id) { sync(this){sync(other){}} } else { sync(other){sync(this){}} }`
        let mut b_id = MiniClassBuilder::new("com/example/IdOrderAcct", "java/lang/Object");
        b_id.add_field(0x0002 | ACC_FINAL, "id", "J");
        let f_id = b_id.fieldref("com/example/IdOrderAcct", "id", "J");
        let mut id_code = vec![OP_ALOAD_0, OP_GETFIELD];
        id_code.extend_from_slice(&u16_be(f_id));
        id_code.extend_from_slice(&[OP_ALOAD_1, OP_GETFIELD]);
        id_code.extend_from_slice(&u16_be(f_id));
        id_code.extend_from_slice(&[OP_LCMP, OP_IFGE]);
        id_code.extend_from_slice(&14i16.to_be_bytes()); // 9 + 14 = 23
        id_code.extend_from_slice(&[
            OP_ALOAD_0,
            OP_MONITORENTER,
            OP_ALOAD_1,
            OP_MONITORENTER,
            OP_ALOAD_1,
            OP_MONITOREXIT,
            OP_ALOAD_0,
            OP_MONITOREXIT,
            OP_GOTO,
        ]);
        id_code.extend_from_slice(&11i16.to_be_bytes()); // 20 + 11 = 31
        id_code.extend_from_slice(&[
            OP_ALOAD_1,
            OP_MONITORENTER,
            OP_ALOAD_0,
            OP_MONITORENTER,
            OP_ALOAD_0,
            OP_MONITOREXIT,
            OP_ALOAD_1,
            OP_MONITOREXIT,
            OP_RETURN,
        ]);
        b_id.add_method(
            0x0001,
            "transfer",
            "(Lcom/example/IdOrderAcct;)V".into(),
            4,
            2,
            id_code.clone(),
            vec![],
        );
        let id_bytes = b_id.build();
        let id_cv = parse_class(&id_bytes).unwrap();
        assert!(run_concurrency_detectors(&[id_cv]).unwrap().is_empty());

        // Negative 2: ternary locals `first = idA < idB ? a : b; second = idA < idB ? b : a;`
        let mut b_tern = MiniClassBuilder::new("com/example/TernaryAcct", "java/lang/Object");
        let m_tid = b_tern.methodref(
            "java/lang/System",
            "identityHashCode",
            "(Ljava/lang/Object;)I",
        );
        let mut tern_code = vec![OP_ALOAD_0, OP_INVOKESTATIC];
        tern_code.extend_from_slice(&u16_be(m_tid));
        tern_code.extend_from_slice(&[OP_ISTORE_2, OP_ALOAD_1, OP_INVOKESTATIC]);
        tern_code.extend_from_slice(&u16_be(m_tid));
        tern_code.extend_from_slice(&[
            OP_ISTORE_3,
            OP_ILOAD_2,
            OP_ILOAD_3,
            OP_IF_ICMPGE,
        ]);
        tern_code.extend_from_slice(&7i16.to_be_bytes()); // 12 + 7 = 19
        tern_code.extend_from_slice(&[OP_ALOAD_0, OP_GOTO]);
        tern_code.extend_from_slice(&4i16.to_be_bytes()); // 16 + 4 = 20
        tern_code.extend_from_slice(&[OP_ALOAD_1, OP_ASTORE, 4, OP_ILOAD_2, OP_ILOAD_3, OP_IF_ICMPGE]);
        tern_code.extend_from_slice(&7i16.to_be_bytes()); // 24 + 7 = 31
        tern_code.extend_from_slice(&[OP_ALOAD_1, OP_GOTO]);
        tern_code.extend_from_slice(&4i16.to_be_bytes()); // 28 + 4 = 32
        tern_code.extend_from_slice(&[
            OP_ALOAD_0,
            OP_ASTORE,
            5,
            OP_ALOAD,
            4,
            OP_MONITORENTER,
            OP_ALOAD,
            5,
            OP_MONITORENTER,
            OP_ALOAD,
            5,
            OP_MONITOREXIT,
            OP_ALOAD,
            4,
            OP_MONITOREXIT,
            OP_RETURN,
        ]);
        b_tern.add_method(
            0x0001,
            "transfer",
            "(Lcom/example/TernaryAcct;)V".into(),
            4,
            6,
            tern_code,
            vec![],
        );
        let tern_bytes = b_tern.build();
        let tern_cv = parse_class(&tern_bytes).unwrap();
        assert!(run_concurrency_detectors(&[tern_cv]).unwrap().is_empty());

        // Positive 3: per-site control dependence — tie-broken block followed by an unguarded
        // symmetric pair in the same method must still report the unguarded site.
        let mut b_mixed = MiniClassBuilder::new("com/example/MixedAcct", "java/lang/Object");
        b_mixed.add_field(0x0002 | ACC_FINAL, "id", "J");
        let fm_id = b_mixed.fieldref("com/example/MixedAcct", "id", "J");
        let mut mixed_code = vec![OP_ALOAD_0, OP_GETFIELD];
        mixed_code.extend_from_slice(&u16_be(fm_id));
        mixed_code.extend_from_slice(&[OP_ALOAD_1, OP_GETFIELD]);
        mixed_code.extend_from_slice(&u16_be(fm_id));
        mixed_code.extend_from_slice(&[OP_LCMP, OP_IFGE]);
        mixed_code.extend_from_slice(&14i16.to_be_bytes());
        mixed_code.extend_from_slice(&[
            OP_ALOAD_0,
            OP_MONITORENTER,
            OP_ALOAD_1,
            OP_MONITORENTER,
            OP_ALOAD_1,
            OP_MONITOREXIT,
            OP_ALOAD_0,
            OP_MONITOREXIT,
            OP_GOTO,
        ]);
        mixed_code.extend_from_slice(&11i16.to_be_bytes());
        mixed_code.extend_from_slice(&[
            OP_ALOAD_1,
            OP_MONITORENTER,
            OP_ALOAD_0,
            OP_MONITORENTER,
            OP_ALOAD_0,
            OP_MONITOREXIT,
            OP_ALOAD_1,
            OP_MONITOREXIT,
            // Unguarded second pair at bci 31:
            OP_ALOAD_0,
            OP_MONITORENTER,
            OP_ALOAD_1,
            OP_MONITORENTER,
            OP_ALOAD_1,
            OP_MONITOREXIT,
            OP_ALOAD_0,
            OP_MONITOREXIT,
            OP_RETURN,
        ]);
        b_mixed.add_method(
            0x0001,
            "transfer",
            "(Lcom/example/MixedAcct;)V".into(),
            4,
            2,
            mixed_code,
            vec![],
        );
        let mixed_bytes = b_mixed.build();
        let mixed_cv = parse_class(&mixed_bytes).unwrap();
        let mixed_findings = run_concurrency_detectors(&[mixed_cv]).unwrap();
        assert_eq!(mixed_findings.len(), 1, "{mixed_findings:#?}");
        assert_eq!(mixed_findings[0].bci, 34);
    }

    #[test]
    fn det07_dcl_branch_polarity_and_outlined_slow_path() {
        // Negative 1: `if (this.h == null) return; synchronized(this) { H cur = this.h; this.h = cur; }`
        let mut b_ret = MiniClassBuilder::new("com/example/DclFastNullRet", "java/lang/Object");
        b_ret.add_field(0x0002, "h", "Ljava/lang/Object;");
        let f_h = b_ret.fieldref("com/example/DclFastNullRet", "h", "Ljava/lang/Object;");
        let mut ret_code = vec![OP_ALOAD_0, OP_GETFIELD];
        ret_code.extend_from_slice(&u16_be(f_h));
        ret_code.push(OP_IFNONNULL);
        ret_code.extend_from_slice(&4i16.to_be_bytes()); // 4 + 4 = 8
        ret_code.extend_from_slice(&[OP_RETURN, OP_ALOAD_0, OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        ret_code.extend_from_slice(&u16_be(f_h));
        ret_code.extend_from_slice(&[OP_ASTORE_1, OP_ALOAD_0, OP_ALOAD_1, OP_PUTFIELD]);
        ret_code.extend_from_slice(&u16_be(f_h));
        ret_code.extend_from_slice(&[OP_ALOAD_0, OP_MONITOREXIT, OP_RETURN]);
        b_ret.add_method(0x0001, "update", "()V".into(), 2, 2, ret_code, vec![]);
        let ret_bytes = b_ret.build();
        let ret_cv = parse_class(&ret_bytes).unwrap();
        assert!(run_concurrency_detectors(&[ret_cv]).unwrap().is_empty());

        // Negative 2: missing second conditional null check inside synchronized block.
        let mut b_noc2 = MiniClassBuilder::new("com/example/DclNoInnerCheck", "java/lang/Object");
        b_noc2.add_field(0x0002, "h", "Ljava/lang/Object;");
        let f_h2 = b_noc2.fieldref("com/example/DclNoInnerCheck", "h", "Ljava/lang/Object;");
        let mut noc2_code = vec![OP_ALOAD_0, OP_GETFIELD];
        noc2_code.extend_from_slice(&u16_be(f_h2));
        noc2_code.push(OP_IFNONNULL);
        noc2_code.extend_from_slice(&17i16.to_be_bytes()); // 4 + 17 = 21
        noc2_code.extend_from_slice(&[OP_ALOAD_0, OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        noc2_code.extend_from_slice(&u16_be(f_h2));
        noc2_code.extend_from_slice(&[OP_ASTORE_1, OP_ALOAD_0, OP_ALOAD_1, OP_PUTFIELD]);
        noc2_code.extend_from_slice(&u16_be(f_h2));
        noc2_code.extend_from_slice(&[OP_ALOAD_0, OP_MONITOREXIT, OP_RETURN]);
        b_noc2.add_method(0x0001, "init", "()V".into(), 2, 2, noc2_code, vec![]);
        let noc2_bytes = b_noc2.build();
        let noc2_cv = parse_class(&noc2_bytes).unwrap();
        assert!(run_concurrency_detectors(&[noc2_cv]).unwrap().is_empty());

        // Positive: outlined slow path at lower BCI (bci 3) reached from check at bci 31.
        let mut b_out = MiniClassBuilder::new("com/example/DclOutlined", "java/lang/Object");
        b_out.add_field(0x0002, "inst", "Ljava/lang/Object;");
        let f_inst = b_out.fieldref("com/example/DclOutlined", "inst", "Ljava/lang/Object;");
        let obj_cls = b_out.class("java/lang/Object");
        let m_obj_init = b_out.methodref("java/lang/Object", "<init>", "()V");
        let mut out_code = vec![OP_GOTO];
        out_code.extend_from_slice(&27i16.to_be_bytes()); // 0 -> 27
        out_code.extend_from_slice(&[OP_ALOAD_0, OP_MONITORENTER, OP_ALOAD_0, OP_GETFIELD]);
        out_code.extend_from_slice(&u16_be(f_inst));
        out_code.push(OP_IFNONNULL);
        out_code.extend_from_slice(&14i16.to_be_bytes()); // 9 + 14 = 23
        out_code.extend_from_slice(&[OP_ALOAD_0, OP_NEW]);
        out_code.extend_from_slice(&u16_be(obj_cls));
        out_code.extend_from_slice(&[OP_DUP, OP_INVOKESPECIAL]);
        out_code.extend_from_slice(&u16_be(m_obj_init));
        out_code.push(OP_PUTFIELD);
        out_code.extend_from_slice(&u16_be(f_inst));
        out_code.extend_from_slice(&[
            OP_ALOAD_0,
            OP_MONITOREXIT,
            OP_ACONST_NULL,
            OP_ARETURN,
            OP_ALOAD_0,
            OP_GETFIELD,
        ]);
        out_code.extend_from_slice(&u16_be(f_inst));
        out_code.push(OP_IFNULL);
        out_code.extend_from_slice(&(-28i16).to_be_bytes()); // 31 - 28 = 3
        out_code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        out_code.extend_from_slice(&u16_be(f_inst));
        out_code.push(OP_ARETURN);
        b_out.add_method(
            0x0001,
            "get",
            "()Ljava/lang/Object;".into(),
            3,
            1,
            out_code,
            vec![],
        );
        let out_bytes = b_out.build();
        let out_cv = parse_class(&out_bytes).unwrap();
        let out_findings = run_concurrency_detectors(&[out_cv]).unwrap();
        assert_eq!(out_findings.len(), 1, "{out_findings:#?}");
        assert_eq!(
            out_findings[0].kind,
            ConcurrencyBugKind::BrokenDoubleCheckedLocking
        );
    }

    #[test]
    fn det08_receiver_identity_and_varhandle_rmw() {
        // Negative 1: `Node n = new Node(); n.gen = this.gen + 1;` (fresh allocation receiver).
        let mut b_fresh = MiniClassBuilder::new("com/example/NodeFresh", "java/lang/Object");
        b_fresh.add_field(0x0002 | ACC_VOLATILE, "gen", "I");
        let f_gen = b_fresh.fieldref("com/example/NodeFresh", "gen", "I");
        let cls_node = b_fresh.class("com/example/NodeFresh");
        let m_node_init = b_fresh.methodref("com/example/NodeFresh", "<init>", "()V");
        let mut fresh_code = vec![OP_NEW];
        fresh_code.extend_from_slice(&u16_be(cls_node));
        fresh_code.extend_from_slice(&[OP_DUP, OP_INVOKESPECIAL]);
        fresh_code.extend_from_slice(&u16_be(m_node_init));
        fresh_code.extend_from_slice(&[OP_ASTORE_1, OP_ALOAD_1, OP_ALOAD_0, OP_GETFIELD]);
        fresh_code.extend_from_slice(&u16_be(f_gen));
        fresh_code.extend_from_slice(&[0x04, OP_IADD, OP_PUTFIELD]);
        fresh_code.extend_from_slice(&u16_be(f_gen));
        fresh_code.push(OP_RETURN);
        b_fresh.add_method(0x0001, "spawn", "()V".into(), 3, 2, fresh_code, vec![]);
        let fresh_bytes = b_fresh.build();
        let fresh_cv = parse_class(&fresh_bytes).unwrap();
        assert!(run_concurrency_detectors(&[fresh_cv]).unwrap().is_empty());

        // Negative 2: distinct receiver `other.gen = this.gen + 1;` and `this.tail.gen = this.head.gen + 1;`.
        let mut b_dist = MiniClassBuilder::new("com/example/NodeDist", "java/lang/Object");
        b_dist.add_field(0x0002 | ACC_VOLATILE, "gen", "I");
        b_dist.add_field(0x0002, "head", "Lcom/example/NodeDist;");
        b_dist.add_field(0x0002, "tail", "Lcom/example/NodeDist;");
        let fd_gen = b_dist.fieldref("com/example/NodeDist", "gen", "I");
        let fd_head = b_dist.fieldref("com/example/NodeDist", "head", "Lcom/example/NodeDist;");
        let fd_tail = b_dist.fieldref("com/example/NodeDist", "tail", "Lcom/example/NodeDist;");
        let mut p_code = vec![OP_ALOAD_1, OP_ALOAD_0, OP_GETFIELD];
        p_code.extend_from_slice(&u16_be(fd_gen));
        p_code.extend_from_slice(&[0x04, OP_IADD, OP_PUTFIELD]);
        p_code.extend_from_slice(&u16_be(fd_gen));
        p_code.push(OP_RETURN);
        b_dist.add_method(
            0x0001,
            "copyNext",
            "(Lcom/example/NodeDist;)V".into(),
            3,
            2,
            p_code,
            vec![],
        );
        let mut f_code = vec![OP_ALOAD_0, OP_GETFIELD];
        f_code.extend_from_slice(&u16_be(fd_tail));
        f_code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        f_code.extend_from_slice(&u16_be(fd_head));
        f_code.push(OP_GETFIELD);
        f_code.extend_from_slice(&u16_be(fd_gen));
        f_code.extend_from_slice(&[0x04, OP_IADD, OP_PUTFIELD]);
        f_code.extend_from_slice(&u16_be(fd_gen));
        f_code.push(OP_RETURN);
        b_dist.add_method(0x0001, "advanceTail", "()V".into(), 3, 1, f_code, vec![]);
        let dist_bytes = b_dist.build();
        let dist_cv = parse_class(&dist_bytes).unwrap();
        assert!(run_concurrency_detectors(&[dist_cv]).unwrap().is_empty());

        // Positive: `VarHandle` RMW `VH.setVolatile(this, (int) VH.getVolatile(this) + 1)`.
        let mut b_vh = MiniClassBuilder::new("com/example/VhCounter", "java/lang/Object");
        b_vh.add_field(
            0x0008 | ACC_FINAL,
            "VH",
            "Ljava/lang/invoke/VarHandle;",
        );
        let f_vh = b_vh.fieldref("com/example/VhCounter", "VH", "Ljava/lang/invoke/VarHandle;");
        let m_vh_get = b_vh.methodref(
            "java/lang/invoke/VarHandle",
            "getVolatile",
            "(Lcom/example/VhCounter;)I",
        );
        let m_vh_set = b_vh.methodref(
            "java/lang/invoke/VarHandle",
            "setVolatile",
            "(Lcom/example/VhCounter;I)V",
        );
        let m_vh_cas = b_vh.methodref(
            "java/lang/invoke/VarHandle",
            "compareAndSet",
            "(Lcom/example/VhCounter;II)Z",
        );
        let mut vh_bad = vec![OP_GETSTATIC];
        vh_bad.extend_from_slice(&u16_be(f_vh));
        vh_bad.extend_from_slice(&[OP_ALOAD_0, OP_INVOKEVIRTUAL]);
        vh_bad.extend_from_slice(&u16_be(m_vh_get));
        vh_bad.extend_from_slice(&[0x04, OP_IADD, OP_ISTORE_1, OP_GETSTATIC]);
        vh_bad.extend_from_slice(&u16_be(f_vh));
        vh_bad.extend_from_slice(&[OP_ALOAD_0, OP_ILOAD_1, OP_INVOKEVIRTUAL]);
        vh_bad.extend_from_slice(&u16_be(m_vh_set));
        vh_bad.push(OP_RETURN);
        b_vh.add_method(0x0001, "incBad", "()V".into(), 4, 2, vh_bad, vec![]);

        // Negative: `VarHandle` write to a distinct target object `other`.
        let mut vh_dist = vec![OP_GETSTATIC];
        vh_dist.extend_from_slice(&u16_be(f_vh));
        vh_dist.extend_from_slice(&[OP_ALOAD_0, OP_INVOKEVIRTUAL]);
        vh_dist.extend_from_slice(&u16_be(m_vh_get));
        vh_dist.extend_from_slice(&[0x04, OP_IADD, OP_ISTORE_2, OP_GETSTATIC]);
        vh_dist.extend_from_slice(&u16_be(f_vh));
        vh_dist.extend_from_slice(&[OP_ALOAD_1, OP_ILOAD_2, OP_INVOKEVIRTUAL]);
        vh_dist.extend_from_slice(&u16_be(m_vh_set));
        vh_dist.push(OP_RETURN);
        b_vh.add_method(
            0x0001,
            "copyToOther",
            "(Lcom/example/VhCounter;)V".into(),
            4,
            3,
            vh_dist,
            vec![],
        );

        // Negative: `VarHandle.compareAndSet` is atomic.
        let mut vh_cas = vec![OP_GETSTATIC];
        vh_cas.extend_from_slice(&u16_be(f_vh));
        vh_cas.extend_from_slice(&[OP_ALOAD_0, OP_INVOKEVIRTUAL]);
        vh_cas.extend_from_slice(&u16_be(m_vh_get));
        vh_cas.extend_from_slice(&[OP_ISTORE_1, OP_GETSTATIC]);
        vh_cas.extend_from_slice(&u16_be(f_vh));
        vh_cas.extend_from_slice(&[OP_ALOAD_0, OP_ILOAD_1, OP_ILOAD_1, 0x04, OP_IADD, OP_INVOKEVIRTUAL]);
        vh_cas.extend_from_slice(&u16_be(m_vh_cas));
        vh_cas.extend_from_slice(&[OP_POP, OP_RETURN]);
        b_vh.add_method(0x0001, "incCas", "()V".into(), 5, 2, vh_cas, vec![]);

        let vh_bytes = b_vh.build();
        let vh_cv = parse_class(&vh_bytes).unwrap();
        let vh_findings = run_concurrency_detectors(&[vh_cv]).unwrap();
        assert_eq!(vh_findings.len(), 1, "{vh_findings:#?}");
        assert_eq!(vh_findings[0].kind, ConcurrencyBugKind::NonAtomicVolatileRmw);
        assert_eq!(vh_findings[0].method_name, "incBad");
    }

    #[test]
    fn det09_nestmate_canonicalization_kotlin_init_and_chk_pdom() {
        // 1. Nestmate canonicalization (`Outer` + `Outer$Inner` + explicit `NestHost`).
        let mut b_outer = MiniClassBuilder::new("com/example/NestOuter", "java/lang/Object");
        b_outer.add_field(0x0001, "state", "I");
        let f_state_o = b_outer.fieldref("com/example/NestOuter", "state", "I");
        let mut reset_code = vec![OP_ALOAD_0, 0x03, OP_PUTFIELD];
        reset_code.extend_from_slice(&u16_be(f_state_o));
        reset_code.push(OP_RETURN);
        b_outer.add_method(
            0x0001 | ACC_SYNCHRONIZED,
            "reset",
            "()V".into(),
            2,
            1,
            reset_code,
            vec![],
        );

        let mut b_inner =
            MiniClassBuilder::new("com/example/NestOuter$Inner", "java/lang/Object");
        b_inner.set_nest_host("com/example/NestOuter");
        let f_state_i = b_inner.fieldref("com/example/NestOuter", "state", "I");
        let mut step_code = vec![OP_ALOAD_1, OP_GETFIELD];
        step_code.extend_from_slice(&u16_be(f_state_i));
        step_code.push(OP_IFNE);
        step_code.extend_from_slice(&8i16.to_be_bytes());
        step_code.extend_from_slice(&[OP_ALOAD_1, 0x04, OP_PUTFIELD]);
        step_code.extend_from_slice(&u16_be(f_state_i));
        step_code.push(OP_RETURN);
        b_inner.add_method(
            0x0001,
            "step",
            "(Lcom/example/NestOuter;)V".into(),
            2,
            2,
            step_code,
            vec![],
        );

        let outer_bytes = b_outer.build();
        let inner_bytes = b_inner.build();
        let outer_cv = parse_class(&outer_bytes).unwrap();
        let inner_cv = parse_class(&inner_bytes).unwrap();
        assert_eq!(inner_cv.nest_host.as_deref(), Some("com/example/NestOuter"));
        let nest_findings = run_concurrency_detectors(&[outer_cv, inner_cv]).unwrap();
        assert_eq!(nest_findings.len(), 1, "{nest_findings:#?}");
        assert_eq!(
            nest_findings[0].kind,
            ConcurrencyBugKind::UnsynchronizedCheckThenAct
        );
        assert_eq!(nest_findings[0].class_name, "com.example.NestOuter$Inner");

        // 2. Kotlin-compiled field initializer (`new ConcurrentHashMap(); checkcast Map; astore_1; aload_0; aload_1; putfield`).
        let mut b_kt = MiniClassBuilder::new("com/example/KtInitMap", "java/lang/Object");
        b_kt.add_field(0x0002 | ACC_FINAL, "cache", "Ljava/util/Map;");
        let f_cache = b_kt.fieldref("com/example/KtInitMap", "cache", "Ljava/util/Map;");
        let cls_chm = b_kt.class("java/util/concurrent/ConcurrentHashMap");
        let cls_map = b_kt.class("java/util/Map");
        let m_chm_init =
            b_kt.methodref("java/util/concurrent/ConcurrentHashMap", "<init>", "()V");
        let m_obj_init = b_kt.methodref("java/lang/Object", "<init>", "()V");
        let mut init_code = vec![OP_ALOAD_0, OP_INVOKESPECIAL];
        init_code.extend_from_slice(&u16_be(m_obj_init));
        init_code.push(OP_NEW);
        init_code.extend_from_slice(&u16_be(cls_chm));
        init_code.extend_from_slice(&[OP_DUP, OP_INVOKESPECIAL]);
        init_code.extend_from_slice(&u16_be(m_chm_init));
        init_code.push(OP_CHECKCAST);
        init_code.extend_from_slice(&u16_be(cls_map));
        init_code.extend_from_slice(&[OP_ASTORE_1, OP_ALOAD_0, OP_ALOAD_1, OP_PUTFIELD]);
        init_code.extend_from_slice(&u16_be(f_cache));
        init_code.push(OP_RETURN);
        b_kt.add_method(0x0001, "<init>", "()V".into(), 3, 2, init_code, vec![]);

        let m_ck = b_kt.iface_methodref("java/util/Map", "containsKey", "(Ljava/lang/Object;)Z");
        let m_put = b_kt.iface_methodref(
            "java/util/Map",
            "put",
            "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
        );
        let mut kt_cta = vec![OP_ALOAD_0, OP_GETFIELD];
        kt_cta.extend_from_slice(&u16_be(f_cache));
        kt_cta.extend_from_slice(&[OP_ALOAD_1, OP_INVOKEINTERFACE]);
        kt_cta.extend_from_slice(&u16_be(m_ck));
        kt_cta.extend_from_slice(&[2, 0, OP_IFNE]);
        kt_cta.extend_from_slice(&15i16.to_be_bytes());
        kt_cta.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        kt_cta.extend_from_slice(&u16_be(f_cache));
        kt_cta.extend_from_slice(&[OP_ALOAD_1, OP_ALOAD_2, OP_INVOKEINTERFACE]);
        kt_cta.extend_from_slice(&u16_be(m_put));
        kt_cta.extend_from_slice(&[3, 0, OP_POP, OP_RETURN]);
        b_kt.add_method(
            0x0001,
            "putIfMissing",
            "(Ljava/lang/Object;Ljava/lang/Object;)V".into(),
            3,
            3,
            kt_cta,
            vec![],
        );
        let kt_bytes = b_kt.build();
        let kt_cv = parse_class(&kt_bytes).unwrap();
        let kt_findings = run_concurrency_detectors(&[kt_cv]).unwrap();
        assert_eq!(kt_findings.len(), 1, "{kt_findings:#?}");
        assert_eq!(
            kt_findings[0].kind,
            ConcurrencyBugKind::UnsynchronizedCheckThenAct
        );

        // 3. Precomputed CHK post-dominators and reachability bitsets: diamond join vs early exit.
        let mut b_cfg = MiniClassBuilder::new("com/example/CfgSmoke", "java/lang/Object");
        b_cfg.add_field(0x0002, "x", "I");
        let fx = b_cfg.fieldref("com/example/CfgSmoke", "x", "I");
        // 0: aload_0; 1: getfield x; 4: ifne +4 (-> 8); 7: return; 8: aload_0; 9: iconst_1; 10: putfield x; 13: return
        let mut join_code = vec![OP_ALOAD_0, OP_GETFIELD];
        join_code.extend_from_slice(&u16_be(fx));
        join_code.push(OP_IFNE);
        join_code.extend_from_slice(&4i16.to_be_bytes());
        join_code.extend_from_slice(&[OP_RETURN, OP_ALOAD_0, 0x04, OP_PUTFIELD]);
        join_code.extend_from_slice(&u16_be(fx));
        join_code.push(OP_RETURN);
        b_cfg.add_method(0x0001, "diamond", "()V".into(), 2, 1, join_code, vec![]);
        let cfg_bytes = b_cfg.build();
        let cfg_cv = parse_class(&cfg_bytes).unwrap();
        let classes = [cfg_cv];
        let prog = ProgramIndex::build(&classes);
        let m = &classes[0].methods[0];
        let am = analyze_method_for_detectors(&prog, &classes[0], m, m.code.as_ref().unwrap())
            .unwrap();
        let br_idx = 2; // ifne at bci 4
        let put_idx = 6; // putfield at bci 10
        assert!(can_exit_avoiding(&am, br_idx, put_idx));
        assert!(cfg_reachable_between(&am, br_idx, put_idx, true, false, None));
        assert!(!am.cfg_analysis.pdom.dominates(
            am.insn_to_block[put_idx],
            am.insn_to_block[br_idx]
        ));
    }

    #[test]
    fn i_stat_14_unrelated_reconverging_or_failing_cas_does_not_suppress_cta() {
        // 1. Reconverging CAS branch BEFORE volatile check:
        //    if (cas.compareAndSet(false, true)) { nop; }
        //    if (!started) started = true;
        // Both arms of the CAS branch reconverge before `getfield started`, so CAS does NOT
        // guard the check-then-act!
        let mut b = MiniClassBuilder::new("com/example/ReconvergeCasCta", "java/lang/Object");
        b.add_field(
            0x0002 | ACC_FINAL,
            "cas",
            "Ljava/util/concurrent/atomic/AtomicBoolean;",
        );
        b.add_field(0x0002 | ACC_VOLATILE, "started", "Z");
        let f_cas = b.fieldref(
            "com/example/ReconvergeCasCta",
            "cas",
            "Ljava/util/concurrent/atomic/AtomicBoolean;",
        );
        let f_started = b.fieldref("com/example/ReconvergeCasCta", "started", "Z");
        let m_cas = b.methodref(
            "java/util/concurrent/atomic/AtomicBoolean",
            "compareAndSet",
            "(ZZ)Z",
        );

        // 0: aload_0; 1: getfield cas; 4: iconst_0; 5: iconst_1; 6: invokevirtual compareAndSet;
        // 9: ifeq +4 (-> 13); 12: nop;
        // 13: aload_0; 14: getfield started; 17: ifne +8 (-> 25); 20: aload_0; 21: iconst_1; 22: putfield started; 25: return
        let mut code = vec![OP_ALOAD_0, OP_GETFIELD];
        code.extend_from_slice(&u16_be(f_cas));
        code.extend_from_slice(&[0x03, 0x04, OP_INVOKEVIRTUAL]);
        code.extend_from_slice(&u16_be(m_cas));
        code.push(OP_IFEQ);
        code.extend_from_slice(&4i16.to_be_bytes()); // 9 + 4 = 13
        code.push(OP_NOP);
        code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        code.extend_from_slice(&u16_be(f_started));
        code.push(OP_IFNE);
        code.extend_from_slice(&8i16.to_be_bytes()); // 17 + 8 = 25
        code.extend_from_slice(&[OP_ALOAD_0, 0x04, OP_PUTFIELD]);
        code.extend_from_slice(&u16_be(f_started));
        code.push(OP_RETURN);
        b.add_method(0x0001, "start", "()V".into(), 3, 1, code, vec![]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let findings = run_concurrency_detectors(&[cv]).unwrap();
        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert_eq!(findings[0].kind, ConcurrencyBugKind::UnsynchronizedCheckThenAct);

        // 2. Protected region inside the FAILING CAS arm (`if (cas.compareAndSet) return; if (!started) started = true;`):
        let mut bf = MiniClassBuilder::new("com/example/FailingArmCasCta", "java/lang/Object");
        bf.add_field(
            0x0002 | ACC_FINAL,
            "cas",
            "Ljava/util/concurrent/atomic/AtomicBoolean;",
        );
        bf.add_field(0x0002 | ACC_VOLATILE, "started", "Z");
        let ff_cas = bf.fieldref(
            "com/example/FailingArmCasCta",
            "cas",
            "Ljava/util/concurrent/atomic/AtomicBoolean;",
        );
        let ff_started = bf.fieldref("com/example/FailingArmCasCta", "started", "Z");
        let mf_cas = bf.methodref(
            "java/util/concurrent/atomic/AtomicBoolean",
            "compareAndSet",
            "(ZZ)Z",
        );
        // 0: aload_0; 1: getfield cas; 4: iconst_0; 5: iconst_1; 6: invokevirtual compareAndSet;
        // 9: ifeq +4 (-> 13); 12: return;
        // 13: aload_0; 14: getfield started; 17: ifne +8 (-> 25); 20: aload_0; 21: iconst_1; 22: putfield started; 25: return
        let mut f_code = vec![OP_ALOAD_0, OP_GETFIELD];
        f_code.extend_from_slice(&u16_be(ff_cas));
        f_code.extend_from_slice(&[0x03, 0x04, OP_INVOKEVIRTUAL]);
        f_code.extend_from_slice(&u16_be(mf_cas));
        f_code.push(OP_IFEQ);
        f_code.extend_from_slice(&4i16.to_be_bytes());
        f_code.push(OP_RETURN);
        f_code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        f_code.extend_from_slice(&u16_be(ff_started));
        f_code.push(OP_IFNE);
        f_code.extend_from_slice(&8i16.to_be_bytes());
        f_code.extend_from_slice(&[OP_ALOAD_0, 0x04, OP_PUTFIELD]);
        f_code.extend_from_slice(&u16_be(ff_started));
        f_code.push(OP_RETURN);
        bf.add_method(0x0001, "start", "()V".into(), 3, 1, f_code, vec![]);
        let f_bytes = bf.build();
        let f_cv = parse_class(&f_bytes).unwrap();
        let f_findings = run_concurrency_detectors(&[f_cv]).unwrap();
        assert_eq!(f_findings.len(), 1, "{f_findings:#?}");
        assert_eq!(f_findings[0].kind, ConcurrencyBugKind::UnsynchronizedCheckThenAct);

        // 3. True CAS guard (`if (!cas.compareAndSet(false, true)) return; if (!started) started = true;`):
        let mut bg = MiniClassBuilder::new("com/example/TrueCasGuardCta", "java/lang/Object");
        bg.add_field(
            0x0002 | ACC_FINAL,
            "cas",
            "Ljava/util/concurrent/atomic/AtomicBoolean;",
        );
        bg.add_field(0x0002 | ACC_VOLATILE, "started", "Z");
        let fg_cas = bg.fieldref(
            "com/example/TrueCasGuardCta",
            "cas",
            "Ljava/util/concurrent/atomic/AtomicBoolean;",
        );
        let fg_started = bg.fieldref("com/example/TrueCasGuardCta", "started", "Z");
        let mg_cas = bg.methodref(
            "java/util/concurrent/atomic/AtomicBoolean",
            "compareAndSet",
            "(ZZ)Z",
        );
        let mut g_code = vec![OP_ALOAD_0, OP_GETFIELD];
        g_code.extend_from_slice(&u16_be(fg_cas));
        g_code.extend_from_slice(&[0x03, 0x04, OP_INVOKEVIRTUAL]);
        g_code.extend_from_slice(&u16_be(mg_cas));
        g_code.push(OP_IFNE);
        g_code.extend_from_slice(&4i16.to_be_bytes());
        g_code.push(OP_RETURN);
        g_code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        g_code.extend_from_slice(&u16_be(fg_started));
        g_code.push(OP_IFNE);
        g_code.extend_from_slice(&8i16.to_be_bytes());
        g_code.extend_from_slice(&[OP_ALOAD_0, 0x04, OP_PUTFIELD]);
        g_code.extend_from_slice(&u16_be(fg_started));
        g_code.push(OP_RETURN);
        bg.add_method(0x0001, "start", "()V".into(), 3, 1, g_code, vec![]);
        let g_bytes = bg.build();
        let g_cv = parse_class(&g_bytes).unwrap();
        assert!(run_concurrency_detectors(&[g_cv]).unwrap().is_empty());
    }

    #[test]
    fn i_stat_15_instance_synchronization_does_not_suppress_static_volatile_rmw_or_cta() {
        // 1. Instance ACC_SYNCHRONIZED method doing static volatile RMW (`count++`) -> MUST report!
        let mut b1 = MiniClassBuilder::new("com/example/StaticVolSyncInst", "java/lang/Object");
        b1.add_field(0x0002 | ACC_STATIC | ACC_VOLATILE, "count", "I");
        let f1 = b1.fieldref("com/example/StaticVolSyncInst", "count", "I");
        let mut c1 = vec![OP_GETSTATIC];
        c1.extend_from_slice(&u16_be(f1));
        c1.extend_from_slice(&[0x04, OP_IADD, OP_PUTSTATIC]);
        c1.extend_from_slice(&u16_be(f1));
        c1.push(OP_RETURN);
        b1.add_method(
            0x0001 | ACC_SYNCHRONIZED,
            "incInstSync",
            "()V".into(),
            2,
            1,
            c1,
            vec![],
        );
        let bytes1 = b1.build();
        let cv1 = parse_class(&bytes1).unwrap();
        let res1 = run_concurrency_detectors(&[cv1]).unwrap();
        assert_eq!(res1.len(), 1, "{res1:#?}");
        assert_eq!(res1[0].kind, ConcurrencyBugKind::NonAtomicVolatileRmw);

        // 2. Explicit `synchronized (this)` / `synchronized (instanceLock)` doing static volatile RMW -> MUST report!
        let mut b2 = MiniClassBuilder::new("com/example/StaticVolMonInst", "java/lang/Object");
        b2.add_field(0x0002 | ACC_STATIC | ACC_VOLATILE, "count", "I");
        b2.add_field(0x0002 | ACC_FINAL, "instLock", "Ljava/lang/Object;");
        let f2 = b2.fieldref("com/example/StaticVolMonInst", "count", "I");
        let fl2 = b2.fieldref("com/example/StaticVolMonInst", "instLock", "Ljava/lang/Object;");
        let mut c2 = vec![OP_ALOAD_0, OP_GETFIELD];
        c2.extend_from_slice(&u16_be(fl2));
        c2.push(OP_MONITORENTER);
        c2.push(OP_GETSTATIC);
        c2.extend_from_slice(&u16_be(f2));
        c2.extend_from_slice(&[0x04, OP_IADD, OP_PUTSTATIC]);
        c2.extend_from_slice(&u16_be(f2));
        c2.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        c2.extend_from_slice(&u16_be(fl2));
        c2.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        b2.add_method(0x0001, "incFieldLock", "()V".into(), 2, 1, c2, vec![]);
        // Plus private helper called only from `synchronized (this)`
        let m_helper = b2.methodref("com/example/StaticVolMonInst", "helper", "()V");
        let mut c2_call = vec![OP_ALOAD_0, OP_MONITORENTER, OP_INVOKESTATIC];
        c2_call.extend_from_slice(&u16_be(m_helper));
        c2_call.extend_from_slice(&[OP_ALOAD_0, OP_MONITOREXIT, OP_RETURN]);
        b2.add_method(0x0001, "callHelper", "()V".into(), 2, 1, c2_call, vec![]);
        let mut c2_help = vec![OP_GETSTATIC];
        c2_help.extend_from_slice(&u16_be(f2));
        c2_help.extend_from_slice(&[0x04, OP_IADD, OP_PUTSTATIC]);
        c2_help.extend_from_slice(&u16_be(f2));
        c2_help.push(OP_RETURN);
        b2.add_method(
            ACC_PRIVATE | ACC_STATIC,
            "helper",
            "()V".into(),
            2,
            0,
            c2_help,
            vec![],
        );
        let bytes2 = b2.build();
        let cv2 = parse_class(&bytes2).unwrap();
        let res2 = run_concurrency_detectors(&[cv2]).unwrap();
        let rmw_methods: BTreeSet<&str> = res2
            .iter()
            .filter(|f| f.kind == ConcurrencyBugKind::NonAtomicVolatileRmw)
            .map(|f| f.method_name.as_str())
            .collect();
        assert_eq!(
            rmw_methods,
            BTreeSet::from(["helper", "incFieldLock"]),
            "{res2:#?}"
        );

        // 3. Static volatile check-then-act inside instance `ACC_SYNCHRONIZED` -> MUST report!
        let mut b3 = MiniClassBuilder::new("com/example/StaticCtaSyncInst", "java/lang/Object");
        b3.add_field(0x0002 | ACC_STATIC | ACC_VOLATILE, "started", "Z");
        let f3 = b3.fieldref("com/example/StaticCtaSyncInst", "started", "Z");
        let mut c3 = vec![OP_GETSTATIC];
        c3.extend_from_slice(&u16_be(f3));
        c3.push(OP_IFNE);
        c3.extend_from_slice(&7i16.to_be_bytes());
        c3.push(0x04);
        c3.push(OP_PUTSTATIC);
        c3.extend_from_slice(&u16_be(f3));
        c3.push(OP_RETURN);
        b3.add_method(
            0x0001 | ACC_SYNCHRONIZED,
            "start",
            "()V".into(),
            2,
            1,
            c3,
            vec![],
        );
        let bytes3 = b3.build();
        let cv3 = parse_class(&bytes3).unwrap();
        let res3 = run_concurrency_detectors(&[cv3]).unwrap();
        assert_eq!(res3.len(), 1, "{res3:#?}");
        assert_eq!(res3[0].kind, ConcurrencyBugKind::UnsynchronizedCheckThenAct);

        // 4. Negative: `static synchronized` or `synchronized (STATIC_LOCK)` / `synchronized (Cls.class)`
        //    DOES properly guard static volatile RMW -> 0 findings!
        let mut b4 = MiniClassBuilder::new("com/example/StaticVolSyncClass", "java/lang/Object");
        b4.add_field(0x0002 | ACC_STATIC | ACC_VOLATILE, "count", "I");
        b4.add_field(0x0002 | ACC_STATIC | ACC_FINAL, "STATIC_LOCK", "Ljava/lang/Object;");
        let f4 = b4.fieldref("com/example/StaticVolSyncClass", "count", "I");
        let fl4 = b4.fieldref("com/example/StaticVolSyncClass", "STATIC_LOCK", "Ljava/lang/Object;");
        let m_guarded = b4.methodref("com/example/StaticVolSyncClass", "guardedHelper", "()V");
        let mut c4a = vec![OP_GETSTATIC];
        c4a.extend_from_slice(&u16_be(f4));
        c4a.extend_from_slice(&[0x04, OP_IADD, OP_PUTSTATIC]);
        c4a.extend_from_slice(&u16_be(f4));
        c4a.push(OP_INVOKESTATIC);
        c4a.extend_from_slice(&u16_be(m_guarded));
        c4a.push(OP_RETURN);
        b4.add_method(
            0x0001 | ACC_SYNCHRONIZED | ACC_STATIC,
            "incStaticSync",
            "()V".into(),
            2,
            0,
            c4a,
            vec![],
        );
        let mut c4_help = vec![OP_GETSTATIC];
        c4_help.extend_from_slice(&u16_be(f4));
        c4_help.extend_from_slice(&[0x04, OP_IADD, OP_PUTSTATIC]);
        c4_help.extend_from_slice(&u16_be(f4));
        c4_help.push(OP_RETURN);
        b4.add_method(
            ACC_PRIVATE | ACC_STATIC,
            "guardedHelper",
            "()V".into(),
            2,
            0,
            c4_help,
            vec![],
        );
        let mut c4b = vec![OP_GETSTATIC];
        c4b.extend_from_slice(&u16_be(fl4));
        c4b.push(OP_MONITORENTER);
        c4b.push(OP_GETSTATIC);
        c4b.extend_from_slice(&u16_be(f4));
        c4b.extend_from_slice(&[0x04, OP_IADD, OP_PUTSTATIC]);
        c4b.extend_from_slice(&u16_be(f4));
        c4b.push(OP_GETSTATIC);
        c4b.extend_from_slice(&u16_be(fl4));
        c4b.extend_from_slice(&[OP_MONITOREXIT, OP_RETURN]);
        b4.add_method(0x0001, "incStaticFieldLock", "()V".into(), 2, 1, c4b, vec![]);
        let bytes4 = b4.build();
        let cv4 = parse_class(&bytes4).unwrap();
        assert!(run_concurrency_detectors(&[cv4]).unwrap().is_empty());
    }

    #[test]
    fn k_stat_08_conditional_trylock_holds_only_on_proven_success_branch() {
        // Case 1: `if (lockA.tryLock()) { v = v + 1; lockA.unlock(); } else { v = v + 1; }`
        // Protected arm must NOT fire RMW; failed arm MUST fire RMW (lock not held on fail arm).
        let mut b1 = MiniClassBuilder::new("com/example/TryLockArms", "java/lang/Object");
        b1.add_field(
            0x0002 | ACC_FINAL,
            "lockA",
            "Ljava/util/concurrent/locks/Lock;",
        );
        b1.add_field(0x0002 | ACC_VOLATILE, "v", "I");
        let f_lock = b1.fieldref(
            "com/example/TryLockArms",
            "lockA",
            "Ljava/util/concurrent/locks/Lock;",
        );
        let f_v = b1.fieldref("com/example/TryLockArms", "v", "I");
        let m_try_lock =
            b1.iface_methodref("java/util/concurrent/locks/Lock", "tryLock", "()Z");
        let m_unlock =
            b1.iface_methodref("java/util/concurrent/locks/Lock", "unlock", "()V");

        // onlyProtectedArm(): if (lockA.tryLock()) { v = v + 1; lockA.unlock(); } -> 0 findings!
        // bci 0:  aload_0 (1)
        // bci 1:  getfield lockA (3)
        // bci 4:  invokeinterface tryLock (5)
        // bci 9:  ifeq -> bci 28 (+19)
        // bci 12: aload_0 (1)
        // bci 13: dup (1)
        // bci 14: getfield v (3)
        // bci 17: iconst_1 (1)
        // bci 18: iadd (1)
        // bci 19: putfield v (3)
        // bci 22: aload_0 (1)
        // bci 23: getfield lockA (3)
        // bci 26: invokeinterface unlock (5) ... wait: bci 26 + 5 = 31; so ifeq +22 -> bci 31!
        let mut safe_code = vec![OP_ALOAD_0, OP_GETFIELD];
        safe_code.extend_from_slice(&u16_be(f_lock));
        safe_code.push(OP_INVOKEINTERFACE);
        safe_code.extend_from_slice(&u16_be(m_try_lock));
        safe_code.extend_from_slice(&[1, 0, OP_IFEQ]);
        safe_code.extend_from_slice(&22i16.to_be_bytes());
        safe_code.extend_from_slice(&[OP_ALOAD_0, OP_DUP, OP_GETFIELD]);
        safe_code.extend_from_slice(&u16_be(f_v));
        safe_code.extend_from_slice(&[0x04, OP_IADD, OP_PUTFIELD]);
        safe_code.extend_from_slice(&u16_be(f_v));
        safe_code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        safe_code.extend_from_slice(&u16_be(f_lock));
        safe_code.push(OP_INVOKEINTERFACE);
        safe_code.extend_from_slice(&u16_be(m_unlock));
        safe_code.extend_from_slice(&[1, 0, OP_RETURN]);
        b1.add_method(0x0001, "onlyProtectedArm", "()V".into(), 4, 1, safe_code, vec![]);

        // failedArmRmw(): boolean ok = lockA.tryLock(); if (ok) { lockA.unlock(); } else { v = v + 1; }
        // bci 0:  aload_0 (1)
        // bci 1:  getfield lockA (3)
        // bci 4:  invokeinterface tryLock (5)
        // bci 9:  istore_1 (1)
        // bci 10: iload_1 (1)
        // bci 11: ifeq -> bci 25 (+14)
        // bci 14: aload_0 (1)
        // bci 15: getfield lockA (3)
        // bci 18: invokeinterface unlock (5)
        // bci 23: goto -> bci 36 (+13)? No, return at 24? Let's just use `return` at bci 23 (1 byte -> else at 24 -> +13 from 11)!
        let mut fail_code = vec![OP_ALOAD_0, OP_GETFIELD];
        fail_code.extend_from_slice(&u16_be(f_lock));
        fail_code.push(OP_INVOKEINTERFACE);
        fail_code.extend_from_slice(&u16_be(m_try_lock));
        fail_code.extend_from_slice(&[0x3C, 0x1B, OP_IFEQ]); // istore_1 (0x3C), iload_1 (0x1B), ifeq
        fail_code.extend_from_slice(&13i16.to_be_bytes()); // 11 + 13 = 24
        fail_code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]); // bci 14..17
        fail_code.extend_from_slice(&u16_be(f_lock));
        fail_code.push(OP_INVOKEINTERFACE); // bci 18..23
        fail_code.extend_from_slice(&u16_be(m_unlock));
        fail_code.extend_from_slice(&[1, 0, OP_RETURN]); // bci 23
        fail_code.extend_from_slice(&[OP_ALOAD_0, OP_DUP, OP_GETFIELD]); // bci 24
        fail_code.extend_from_slice(&u16_be(f_v));
        fail_code.extend_from_slice(&[0x04, OP_IADD, OP_PUTFIELD]);
        fail_code.extend_from_slice(&u16_be(f_v));
        fail_code.push(OP_RETURN);
        b1.add_method(0x0001, "failedArmRmw", "()V".into(), 4, 2, fail_code, vec![]);

        // uninspectedTryLockRmw(): lockA.tryLock(); pop; v = v + 1; -> tryLock uninspected => NOT definitely held => RMW fires!
        let mut uninspected = vec![OP_ALOAD_0, OP_GETFIELD];
        uninspected.extend_from_slice(&u16_be(f_lock));
        uninspected.push(OP_INVOKEINTERFACE);
        uninspected.extend_from_slice(&u16_be(m_try_lock));
        uninspected.extend_from_slice(&[1, 0, OP_POP, OP_ALOAD_0, OP_DUP, OP_GETFIELD]);
        uninspected.extend_from_slice(&u16_be(f_v));
        uninspected.extend_from_slice(&[0x04, OP_IADD, OP_PUTFIELD]);
        uninspected.extend_from_slice(&u16_be(f_v));
        uninspected.push(OP_RETURN);
        b1.add_method(
            0x0001,
            "uninspectedTryLockRmw",
            "()V".into(),
            4,
            1,
            uninspected,
            vec![],
        );

        let bytes1 = b1.build();
        let cv1 = parse_class(&bytes1).unwrap();
        let findings1 = run_concurrency_detectors(&[cv1]).unwrap();
        assert!(
            !findings1.iter().any(|f| f.method_name == "onlyProtectedArm"),
            "proven tryLock success branch must guard body: {findings1:#?}"
        );
        assert!(
            findings1
                .iter()
                .any(|f| f.kind == ConcurrencyBugKind::NonAtomicVolatileRmw && f.method_name == "failedArmRmw"),
            "failed tryLock branch must NOT treat lock as held: {findings1:#?}"
        );
        assert!(
            findings1.iter().any(|f| {
                f.kind == ConcurrencyBugKind::NonAtomicVolatileRmw
                    && f.method_name == "uninspectedTryLockRmw"
            }),
            "uninspected tryLock result must NOT update definitely-held locks: {findings1:#?}"
        );

        // Case 2: LAOG behavior for uninspected vs failed vs proven tryLock (incl. timed tryLock & StampedLock.tryWriteLock)
        let mut b2 = MiniClassBuilder::new("com/example/TryLockLaog", "java/lang/Object");
        b2.add_field(
            0x0002 | ACC_FINAL,
            "lockA",
            "Ljava/util/concurrent/locks/Lock;",
        );
        b2.add_field(
            0x0002 | ACC_FINAL,
            "lockB",
            "Ljava/util/concurrent/locks/Lock;",
        );
        b2.add_field(
            0x0002 | ACC_FINAL,
            "sl",
            "Ljava/util/concurrent/locks/StampedLock;",
        );
        b2.add_field(0x0002 | ACC_VOLATILE, "count", "I");
        let f_la = b2.fieldref(
            "com/example/TryLockLaog",
            "lockA",
            "Ljava/util/concurrent/locks/Lock;",
        );
        let f_lb = b2.fieldref(
            "com/example/TryLockLaog",
            "lockB",
            "Ljava/util/concurrent/locks/Lock;",
        );
        let f_sl = b2.fieldref(
            "com/example/TryLockLaog",
            "sl",
            "Ljava/util/concurrent/locks/StampedLock;",
        );
        let f_cnt = b2.fieldref("com/example/TryLockLaog", "count", "I");
        let m_lock = b2.iface_methodref("java/util/concurrent/locks/Lock", "lock", "()V");
        let m_unlock2 = b2.iface_methodref("java/util/concurrent/locks/Lock", "unlock", "()V");
        let m_try_timed = b2.iface_methodref(
            "java/util/concurrent/locks/Lock",
            "tryLock",
            "(JLjava/util/concurrent/TimeUnit;)Z",
        );
        let m_sl_try_write =
            b2.methodref("java/util/concurrent/locks/StampedLock", "tryWriteLock", "()J");
        let m_sl_unlock_write = b2.methodref(
            "java/util/concurrent/locks/StampedLock",
            "unlockWrite",
            "(J)V",
        );

        // uninspectedStillMayHold():
        //   lockA.tryLock(1L, null); pop; lockB.lock(); lockB.unlock();
        //   -> uninspected tryLock keeps lockA in may_held_locks (`held_before` on lockB.lock()).
        let mut uninsp_laog = vec![OP_ALOAD_0, OP_GETFIELD];
        uninsp_laog.extend_from_slice(&u16_be(f_la));
        uninsp_laog.extend_from_slice(&[0x0A, OP_ACONST_NULL, OP_INVOKEINTERFACE]); // LCONST_1 = 0x0A
        uninsp_laog.extend_from_slice(&u16_be(m_try_timed));
        uninsp_laog.extend_from_slice(&[4, 0, OP_POP, OP_ALOAD_0, OP_GETFIELD]);
        uninsp_laog.extend_from_slice(&u16_be(f_lb));
        uninsp_laog.push(OP_INVOKEINTERFACE);
        uninsp_laog.extend_from_slice(&u16_be(m_lock));
        uninsp_laog.extend_from_slice(&[1, 0, OP_ALOAD_0, OP_GETFIELD]);
        uninsp_laog.extend_from_slice(&u16_be(f_lb));
        uninsp_laog.push(OP_INVOKEINTERFACE);
        uninsp_laog.extend_from_slice(&u16_be(m_unlock2));
        uninsp_laog.extend_from_slice(&[1, 0, OP_RETURN]);
        b2.add_method(
            0x0001,
            "uninspectedStillMayHold",
            "()V".into(),
            5,
            1,
            uninsp_laog,
            vec![],
        );

        // timedFailedBranchNoEdge():
        //   if (lockA.tryLock(1L, null)) { return; } lockB.lock(); lockB.unlock();
        //   bci 0:  aload_0
        //   bci 1:  getfield lockA
        //   bci 4:  lconst_1
        //   bci 5:  aconst_null
        //   bci 6:  invokeinterface tryLock(J, TimeUnit)Z (5 bytes -> 11)
        //   bci 11: ifeq -> bci 15 (+4)
        //   bci 14: return
        //   bci 15: aload_0; getfield lockB; lock(); aload_0; getfield lockB; unlock(); return;
        let mut timed_fail = vec![OP_ALOAD_0, OP_GETFIELD];
        timed_fail.extend_from_slice(&u16_be(f_la));
        timed_fail.extend_from_slice(&[0x0A, OP_ACONST_NULL, OP_INVOKEINTERFACE]);
        timed_fail.extend_from_slice(&u16_be(m_try_timed));
        timed_fail.extend_from_slice(&[4, 0, OP_IFEQ]);
        timed_fail.extend_from_slice(&4i16.to_be_bytes());
        timed_fail.push(OP_RETURN);
        timed_fail.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        timed_fail.extend_from_slice(&u16_be(f_lb));
        timed_fail.push(OP_INVOKEINTERFACE);
        timed_fail.extend_from_slice(&u16_be(m_lock));
        timed_fail.extend_from_slice(&[1, 0, OP_ALOAD_0, OP_GETFIELD]);
        timed_fail.extend_from_slice(&u16_be(f_lb));
        timed_fail.push(OP_INVOKEINTERFACE);
        timed_fail.extend_from_slice(&u16_be(m_unlock2));
        timed_fail.extend_from_slice(&[1, 0, OP_RETURN]);
        b2.add_method(
            0x0001,
            "timedFailedBranchNoEdge",
            "()V".into(),
            5,
            1,
            timed_fail,
            vec![],
        );

        // stampedSuccessAndFail():
        //   long s = sl.tryWriteLock();
        //   if (s != 0L) { count = count + 1; sl.unlockWrite(s); }
        //   else { count = count + 1; }
        //
        //   bci 0:  aload_0 (1)
        //   bci 1:  getfield sl (3)
        //   bci 4:  invokevirtual tryWriteLock (3)
        //   bci 7:  lstore_1 (1) [0x40]
        //   bci 8:  lload_1 (1)  [0x1F]
        //   bci 9:  lconst_0 (1) [0x09]
        //   bci 10: lcmp (1)
        //   bci 11: ifeq -> fail (bci 30 -> +19)
        //   bci 14: aload_0; dup; getfield count; iconst_1; iadd; putfield count (10 bytes -> 24)
        //   bci 24: aload_0; getfield sl; lload_1; invokevirtual unlockWrite; return (9 bytes -> 33? let's count: aload_0=1, getfield=3, lload_1=1, invoke=3, return=1 -> 9 -> 33; so ifeq +22 -> bci 33!)
        //   bci 33: aload_0; dup; getfield count; iconst_1; iadd; putfield count; return
        let mut sl_code = vec![OP_ALOAD_0, OP_GETFIELD];
        sl_code.extend_from_slice(&u16_be(f_sl));
        sl_code.push(OP_INVOKEVIRTUAL);
        sl_code.extend_from_slice(&u16_be(m_sl_try_write));
        sl_code.extend_from_slice(&[0x40, 0x1F, 0x09, OP_LCMP, OP_IFEQ]);
        sl_code.extend_from_slice(&22i16.to_be_bytes());
        sl_code.extend_from_slice(&[OP_ALOAD_0, OP_DUP, OP_GETFIELD]);
        sl_code.extend_from_slice(&u16_be(f_cnt));
        sl_code.extend_from_slice(&[0x04, OP_IADD, OP_PUTFIELD]);
        sl_code.extend_from_slice(&u16_be(f_cnt));
        sl_code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        sl_code.extend_from_slice(&u16_be(f_sl));
        sl_code.extend_from_slice(&[0x1F, OP_INVOKEVIRTUAL]);
        sl_code.extend_from_slice(&u16_be(m_sl_unlock_write));
        sl_code.push(OP_RETURN);
        let fail_rmw_bci = sl_code.len() as u32;
        sl_code.extend_from_slice(&[OP_ALOAD_0, OP_DUP, OP_GETFIELD]);
        sl_code.extend_from_slice(&u16_be(f_cnt));
        sl_code.extend_from_slice(&[0x04, OP_IADD, OP_PUTFIELD]);
        sl_code.extend_from_slice(&u16_be(f_cnt));
        sl_code.push(OP_RETURN);
        b2.add_method(
            0x0001,
            "stampedSuccessAndFail",
            "()V".into(),
            6,
            3,
            sl_code,
            vec![],
        );

        let bytes2 = b2.build();
        let cv2 = parse_class(&bytes2).unwrap();
        let classes2 = [cv2];
        let prog2 = ProgramIndex::build(&classes2);

        let m_uninsp = classes2[0]
            .methods
            .iter()
            .find(|m| m.name == "uninspectedStillMayHold")
            .unwrap();
        let am_uninsp = analyze_method_for_detectors(
            &prog2,
            &classes2[0],
            m_uninsp,
            m_uninsp.code.as_ref().unwrap(),
        )
        .unwrap();
        let lock_b_acq = am_uninsp
            .lock_acquires
            .iter()
            .find(|a| {
                a.lock
                    == LockId::Field(
                        "com/example/TryLockLaog".into(),
                        "lockB".into(),
                        "Ljava/util/concurrent/locks/Lock;".into(),
                    )
            })
            .expect("lockB acquire must be recorded");
        assert!(
            lock_b_acq.held_before.contains(&LockId::Field(
                "com/example/TryLockLaog".into(),
                "lockA".into(),
                "Ljava/util/concurrent/locks/Lock;".into()
            )),
            "uninspected timed tryLock should remain in may_held_locks (held_before): {:?}",
            lock_b_acq.held_before
        );
        // Meanwhile min_lock_depth at lockB.lock() must stay 0 because timed tryLock wasn't checked!
        let lock_b_idx = am_uninsp.bci_to_idx[&lock_b_acq.bci];
        assert_eq!(am_uninsp.min_lock_depth[lock_b_idx], 0);

        let m_tf = classes2[0]
            .methods
            .iter()
            .find(|m| m.name == "timedFailedBranchNoEdge")
            .unwrap();
        let am_tf = analyze_method_for_detectors(
            &prog2,
            &classes2[0],
            m_tf,
            m_tf.code.as_ref().unwrap(),
        )
        .unwrap();
        let lb_fail_acq = am_tf
            .lock_acquires
            .iter()
            .find(|a| {
                a.lock
                    == LockId::Field(
                        "com/example/TryLockLaog".into(),
                        "lockB".into(),
                        "Ljava/util/concurrent/locks/Lock;".into(),
                    )
            })
            .unwrap();
        assert!(
            lb_fail_acq.held_before.is_empty(),
            "proven failed timed tryLock branch must clear lockA from may_held_locks: {:?}",
            lb_fail_acq.held_before
        );

        let m_sl = classes2[0]
            .methods
            .iter()
            .find(|m| m.name == "stampedSuccessAndFail")
            .unwrap();
        let am_sl = analyze_method_for_detectors(
            &prog2,
            &classes2[0],
            m_sl,
            m_sl.code.as_ref().unwrap(),
        )
        .unwrap();
        // Inside success branch (`sl.unlockWrite`), min_lock_depth is 1; inside else branch (`fail_rmw_bci`), 0!
        let fail_rmw_idx = am_sl.bci_to_idx[&fail_rmw_bci];
        assert_eq!(am_sl.min_lock_depth[fail_rmw_idx], 0);
        let findings2 = run_concurrency_detectors(&classes2).unwrap();
        let sl_rmw = findings2
            .iter()
            .find(|f| {
                f.kind == ConcurrencyBugKind::NonAtomicVolatileRmw
                    && f.method_name == "stampedSuccessAndFail"
            })
            .expect("else branch after `if (s != 0L)` must detect unlocked RMW");
        assert!(
            sl_rmw.bci >= fail_rmw_bci,
            "RMW finding must originate from the fail branch (got bci {}, expected >= {})",
            sl_rmw.bci,
            fail_rmw_bci
        );
    }

    #[test]
    fn k_stat_09_field_resolution_keys_by_owner_name_and_descriptor() {
        // Classfile has TWO fields named `counter`:
        //   - `volatile counter:I` -> unlocked `counter = counter + 1` MUST trigger NonAtomicVolatileRmw!
        //   - non-volatile `counter:J` -> spin loop `while (counter == 0L) {}` MUST trigger MissingVolatileSpinLoop!
        let mut b = MiniClassBuilder::new("com/example/DupFieldDesc", "java/lang/Object");
        b.add_field(0x0002 | ACC_VOLATILE, "counter", "I");
        b.add_field(0x0002, "counter", "J");
        let f_cnt_i = b.fieldref("com/example/DupFieldDesc", "counter", "I");
        let f_cnt_j = b.fieldref("com/example/DupFieldDesc", "counter", "J");

        // spinLong(): while (this.counter /* :J */ == 0L) {}
        // bci 0: aload_0
        // bci 1: getfield counter:J
        // bci 4: lconst_0
        // bci 5: lcmp
        // bci 6: ifeq -> bci 0 (-6)
        // bci 9: return
        let mut spin_code = vec![OP_ALOAD_0, OP_GETFIELD];
        spin_code.extend_from_slice(&u16_be(f_cnt_j));
        spin_code.extend_from_slice(&[0x09, OP_LCMP, OP_IFEQ]);
        spin_code.extend_from_slice(&(-6i16).to_be_bytes());
        spin_code.push(OP_RETURN);
        b.add_method(0x0001, "spinLong", "()V".into(), 4, 1, spin_code, vec![]);

        // bumpLong(): this.counter /* :J */ = 1L (so `is_field_written_outside_init` is true for `:J`)
        let mut bump_j = vec![OP_ALOAD_0, 0x0A, OP_PUTFIELD];
        bump_j.extend_from_slice(&u16_be(f_cnt_j));
        bump_j.push(OP_RETURN);
        b.add_method(0x0001, "bumpLong", "()V".into(), 3, 1, bump_j, vec![]);

        // incVolatileInt(): this.counter /* :I */ = this.counter /* :I */ + 1;
        let mut inc_i = vec![OP_ALOAD_0, OP_DUP, OP_GETFIELD];
        inc_i.extend_from_slice(&u16_be(f_cnt_i));
        inc_i.extend_from_slice(&[0x04, OP_IADD, OP_PUTFIELD]);
        inc_i.extend_from_slice(&u16_be(f_cnt_i));
        inc_i.push(OP_RETURN);
        b.add_method(
            0x0001,
            "incVolatileInt",
            "()V".into(),
            3,
            1,
            inc_i,
            vec![],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let findings = run_concurrency_detectors(&[cv]).unwrap();

        assert!(
            findings.iter().any(|f| {
                f.kind == ConcurrencyBugKind::MissingVolatileSpinLoop
                    && f.method_name == "spinLong"
                    && f.field_or_lock == "com.example.DupFieldDesc.counter:J"
            }),
            "non-volatile counter:J must NOT be shadowed by volatile counter:I: {findings:#?}"
        );
        assert!(
            findings.iter().any(|f| {
                f.kind == ConcurrencyBugKind::NonAtomicVolatileRmw
                    && f.method_name == "incVolatileInt"
                    && f.field_or_lock == "com.example.DupFieldDesc.counter:I"
            }),
            "volatile counter:I must NOT be shadowed by non-volatile counter:J: {findings:#?}"
        );
    }

    #[test]
    fn l_stat_08_spin_detector_does_not_treat_plain_atomic_varhandle_unsafe_as_barriers() {
        let mut b = MiniClassBuilder::new("com/example/PlainSpinCases", "java/lang/Object");
        b.add_field(0x0002, "ready", "Z");
        b.add_field(0x0002, "ai", "Ljava/util/concurrent/atomic/AtomicInteger;");
        b.add_field(0x0002, "vh", "Ljava/lang/invoke/VarHandle;");
        b.add_field(0x0002, "unsafe", "Lsun/misc/Unsafe;");

        let f_ready = b.fieldref("com/example/PlainSpinCases", "ready", "Z");
        let f_ai = b.fieldref(
            "com/example/PlainSpinCases",
            "ai",
            "Ljava/util/concurrent/atomic/AtomicInteger;",
        );
        let f_vh = b.fieldref(
            "com/example/PlainSpinCases",
            "vh",
            "Ljava/lang/invoke/VarHandle;",
        );
        let f_unsafe = b.fieldref("com/example/PlainSpinCases", "unsafe", "Lsun/misc/Unsafe;");

        let m_ai_get_plain = b.methodref(
            "java/util/concurrent/atomic/AtomicInteger",
            "getPlain",
            "()I",
        );
        let m_ai_set_plain = b.methodref(
            "java/util/concurrent/atomic/AtomicInteger",
            "setPlain",
            "(I)V",
        );
        let m_ai_get_opaque = b.methodref(
            "java/util/concurrent/atomic/AtomicInteger",
            "getOpaque",
            "()I",
        );
        let m_ai_get = b.methodref("java/util/concurrent/atomic/AtomicInteger", "get", "()I");
        let m_vh_get = b.methodref(
            "java/lang/invoke/VarHandle",
            "get",
            "(Ljava/lang/Object;)I",
        );
        let m_vh_get_volatile = b.methodref(
            "java/lang/invoke/VarHandle",
            "getVolatile",
            "(Ljava/lang/Object;)I",
        );
        let m_vh_fence = b.methodref("java/lang/invoke/VarHandle", "acquireFence", "()V");
        let m_unsafe_get_int = b.methodref("sun/misc/Unsafe", "getInt", "(Ljava/lang/Object;J)I");
        let m_unsafe_get_int_vol =
            b.methodref("sun/misc/Unsafe", "getIntVolatile", "(Ljava/lang/Object;J)I");

        // Write `ready` outside <init> so spin detector treats it as non-effectively-final.
        let mut setter = vec![OP_ALOAD_0, 0x04, OP_PUTFIELD];
        setter.extend_from_slice(&u16_be(f_ready));
        setter.push(OP_RETURN);
        b.add_method(0x0001, "setReady", "()V".into(), 2, 1, setter, vec![]);

        // Helper to emit: while (!this.ready) { <body_insns>; }
        let emit_spin_with_call = |code: &mut Vec<u8>, body: Vec<u8>| {
            let body_len = body.len() as i16;
            code.extend(body);
            code.push(OP_ALOAD_0);
            code.push(OP_GETFIELD);
            code.extend_from_slice(&u16_be(f_ready));
            code.push(OP_IFEQ);
            // Branch offset back to 0: -(body_len + 4)
            code.extend_from_slice(&(-(body_len + 4)).to_be_bytes());
            code.push(OP_RETURN);
        };

        // Positive 1: AtomicInteger.getPlain() -> NOT a barrier and NOT progression -> MUST report.
        let mut c1 = Vec::new();
        let mut body1 = vec![OP_ALOAD_0, OP_GETFIELD];
        body1.extend_from_slice(&u16_be(f_ai));
        body1.push(OP_INVOKEVIRTUAL);
        body1.extend_from_slice(&u16_be(m_ai_get_plain));
        body1.push(OP_POP);
        emit_spin_with_call(&mut c1, body1);
        b.add_method(0x0001, "spinAiGetPlain", "()V".into(), 4, 1, c1, vec![]);

        // Positive 2: AtomicInteger.setPlain(1) -> MUST report.
        let mut c2 = Vec::new();
        let mut body2 = vec![OP_ALOAD_0, OP_GETFIELD];
        body2.extend_from_slice(&u16_be(f_ai));
        body2.push(0x04); // iconst_1
        body2.push(OP_INVOKEVIRTUAL);
        body2.extend_from_slice(&u16_be(m_ai_set_plain));
        emit_spin_with_call(&mut c2, body2);
        b.add_method(0x0001, "spinAiSetPlain", "()V".into(), 4, 1, c2, vec![]);

        // Positive 3: AtomicInteger.getOpaque() -> weak opaque, NOT a cross-field barrier -> MUST report.
        let mut c3 = Vec::new();
        let mut body3 = vec![OP_ALOAD_0, OP_GETFIELD];
        body3.extend_from_slice(&u16_be(f_ai));
        body3.push(OP_INVOKEVIRTUAL);
        body3.extend_from_slice(&u16_be(m_ai_get_opaque));
        body3.push(OP_POP);
        emit_spin_with_call(&mut c3, body3);
        b.add_method(0x0001, "spinAiGetOpaque", "()V".into(), 4, 1, c3, vec![]);

        // Positive 4: VarHandle.get(this) (plain access mode) -> MUST report.
        let mut c4 = Vec::new();
        let mut body4 = vec![OP_ALOAD_0, OP_GETFIELD];
        body4.extend_from_slice(&u16_be(f_vh));
        body4.push(OP_ALOAD_0);
        body4.push(OP_INVOKEVIRTUAL);
        body4.extend_from_slice(&u16_be(m_vh_get));
        body4.push(OP_POP);
        emit_spin_with_call(&mut c4, body4);
        b.add_method(0x0001, "spinVhGetPlain", "()V".into(), 4, 1, c4, vec![]);

        // Positive 5: Unsafe.getInt(this, 0L) (plain read) -> MUST report.
        let mut c5 = Vec::new();
        let mut body5 = vec![OP_ALOAD_0, OP_GETFIELD];
        body5.extend_from_slice(&u16_be(f_unsafe));
        body5.push(OP_ALOAD_0);
        body5.push(0x09); // lconst_0
        body5.push(OP_INVOKEVIRTUAL);
        body5.extend_from_slice(&u16_be(m_unsafe_get_int));
        body5.push(OP_POP);
        emit_spin_with_call(&mut c5, body5);
        b.add_method(0x0001, "spinUnsafeGetIntPlain", "()V".into(), 5, 1, c5, vec![]);

        // Negative 1: AtomicInteger.get() (volatile read) -> IS a barrier -> 0 findings.
        let mut n1 = Vec::new();
        let mut nbody1 = vec![OP_ALOAD_0, OP_GETFIELD];
        nbody1.extend_from_slice(&u16_be(f_ai));
        nbody1.push(OP_INVOKEVIRTUAL);
        nbody1.extend_from_slice(&u16_be(m_ai_get));
        nbody1.push(OP_POP);
        emit_spin_with_call(&mut n1, nbody1);
        b.add_method(0x0001, "spinAiGetVolatile", "()V".into(), 4, 1, n1, vec![]);

        // Negative 2: VarHandle.getVolatile(this) -> IS a barrier -> 0 findings.
        let mut n2 = Vec::new();
        let mut nbody2 = vec![OP_ALOAD_0, OP_GETFIELD];
        nbody2.extend_from_slice(&u16_be(f_vh));
        nbody2.push(OP_ALOAD_0);
        nbody2.push(OP_INVOKEVIRTUAL);
        nbody2.extend_from_slice(&u16_be(m_vh_get_volatile));
        nbody2.push(OP_POP);
        emit_spin_with_call(&mut n2, nbody2);
        b.add_method(0x0001, "spinVhGetVolatile", "()V".into(), 4, 1, n2, vec![]);

        // Negative 3: VarHandle.acquireFence() -> IS a barrier -> 0 findings.
        let mut n3 = Vec::new();
        let mut nbody3 = vec![OP_INVOKESTATIC];
        nbody3.extend_from_slice(&u16_be(m_vh_fence));
        emit_spin_with_call(&mut n3, nbody3);
        b.add_method(0x0001, "spinVhFence", "()V".into(), 4, 1, n3, vec![]);

        // Negative 4: Unsafe.getIntVolatile(this, 0L) -> IS a barrier -> 0 findings.
        let mut n4 = Vec::new();
        let mut nbody4 = vec![OP_ALOAD_0, OP_GETFIELD];
        nbody4.extend_from_slice(&u16_be(f_unsafe));
        nbody4.push(OP_ALOAD_0);
        nbody4.push(0x09); // lconst_0
        nbody4.push(OP_INVOKEVIRTUAL);
        nbody4.extend_from_slice(&u16_be(m_unsafe_get_int_vol));
        nbody4.push(OP_POP);
        emit_spin_with_call(&mut n4, nbody4);
        b.add_method(0x0001, "spinUnsafeGetIntVol", "()V".into(), 5, 1, n4, vec![]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let findings = run_concurrency_detectors(&[cv]).unwrap();
        let spin_methods: BTreeSet<&str> = findings
            .iter()
            .filter(|f| f.kind == ConcurrencyBugKind::MissingVolatileSpinLoop)
            .map(|f| f.method_name.as_str())
            .collect();

        for expected in [
            "spinAiGetPlain",
            "spinAiSetPlain",
            "spinAiGetOpaque",
            "spinVhGetPlain",
            "spinUnsafeGetIntPlain",
        ] {
            assert!(
                spin_methods.contains(expected),
                "plain/non-barrier method {expected} must trigger MissingVolatileSpinLoop; got {spin_methods:?}"
            );
        }
        for suppressed in [
            "spinAiGetVolatile",
            "spinVhGetVolatile",
            "spinVhFence",
            "spinUnsafeGetIntVol",
        ] {
            assert!(
                !spin_methods.contains(suppressed),
                "barrier method {suppressed} must NOT trigger MissingVolatileSpinLoop; got {spin_methods:?}"
            );
        }
    }

    #[test]
    fn m_stat_06_resolve_field_flags_uses_jvms_5432_dfs_over_interfaces() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        // I1Parent declares `static volatile int counter` (ACC_VOLATILE).
        let mut i1_parent = ClassBuilder::new("com/example/I1Parent");
        i1_parent.access_flags(0x0200 | 0x0400 | 0x0001); // ACC_INTERFACE | ACC_ABSTRACT | ACC_PUBLIC
        i1_parent.add_field(0x0001 | ACC_STATIC | ACC_VOLATILE, "counter", "I");

        // I1 extends I1Parent (no fields).
        let mut i1 = ClassBuilder::new("com/example/I1");
        i1.access_flags(0x0200 | 0x0400 | 0x0001);
        i1.add_interface("com/example/I1Parent");

        // I2 declares `static int counter` (NOT volatile).
        let mut i2 = ClassBuilder::new("com/example/I2");
        i2.access_flags(0x0200 | 0x0400 | 0x0001);
        i2.add_field(0x0001 | ACC_STATIC, "counter", "I");

        // Base declares `static int counter` (NOT volatile).
        let mut base = ClassBuilder::new("com/example/FieldBase");
        base.add_field(0x0001 | ACC_STATIC, "counter", "I");

        // Impl extends FieldBase implements [I1, I2] and performs `Impl.counter++` without sync.
        let mut impl_cls = ClassBuilder::new("com/example/FieldImpl");
        impl_cls
            .super_class(Some("com/example/FieldBase"))
            .add_interface("com/example/I1")
            .add_interface("com/example/I2");
        let f_counter = impl_cls.add_fieldref("com/example/FieldImpl", "counter", "I");
        let mut code = vec![OP_GETSTATIC];
        code.extend_from_slice(&u16_be(f_counter));
        code.push(0x04); // iconst_1
        code.push(OP_IADD);
        code.push(OP_PUTSTATIC);
        code.extend_from_slice(&u16_be(f_counter));
        code.push(OP_RETURN);
        impl_cls.add_method(0x0001 | ACC_STATIC, "inc", "()V", Some(code));

        let b_i1p = i1_parent.build();
        let b_i1 = i1.build();
        let b_i2 = i2.build();
        let b_base = base.build();
        let b_impl = impl_cls.build();
        let cvs = vec![
            parse_class(&b_i1p).unwrap(),
            parse_class(&b_i1).unwrap(),
            parse_class(&b_i2).unwrap(),
            parse_class(&b_base).unwrap(),
            parse_class(&b_impl).unwrap(),
        ];

        let prog = ProgramIndex::build(&cvs);
        let (decl_owner, flags) = prog
            .resolve_field_flags("com/example/FieldImpl", "counter", "I")
            .expect("FieldImpl.counter must resolve");
        assert_eq!(
            decl_owner, "com/example/I1Parent",
            "JVMS §5.4.3.2 recursive DFS must find I1Parent before I2 (BFS) and FieldBase"
        );
        assert_ne!(flags & ACC_VOLATILE, 0);

        let findings = run_concurrency_detectors(&cvs).unwrap();
        assert!(
            findings.iter().any(|f| {
                f.kind == ConcurrencyBugKind::NonAtomicVolatileRmw && f.method_name == "inc"
            }),
            "resolving volatile I1Parent.counter must detect NonAtomicVolatileRmw: {findings:#?}"
        );
    }

    #[test]
    fn m_stat_04_reentrant_lock_and_monitorexit_preserve_may_held_locks() {
        let mut b = MiniClassBuilder::new("com/example/ReentrantLocks", "java/lang/Object");
        b.add_field(0x0002 | ACC_FINAL, "lockA", "Ljava/util/concurrent/locks/Lock;");
        b.add_field(0x0002 | ACC_FINAL, "lockB", "Ljava/util/concurrent/locks/Lock;");
        let f_la = b.fieldref("com/example/ReentrantLocks", "lockA", "Ljava/util/concurrent/locks/Lock;");
        let f_lb = b.fieldref("com/example/ReentrantLocks", "lockB", "Ljava/util/concurrent/locks/Lock;");
        let m_lock = b.iface_methodref("java/util/concurrent/locks/Lock", "lock", "()V");
        let m_try = b.iface_methodref("java/util/concurrent/locks/Lock", "tryLock", "()Z");
        let m_unlock = b.iface_methodref("java/util/concurrent/locks/Lock", "unlock", "()V");

        // 1. reentrantLockUnlockOrder():
        //    lockA.lock(); lockA.lock(); lockA.unlock(); lockB.lock(); lockB.unlock(); lockA.unlock();
        let mut c1 = Vec::new();
        for _ in 0..2 {
            c1.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
            c1.extend_from_slice(&u16_be(f_la));
            c1.push(OP_INVOKEINTERFACE);
            c1.extend_from_slice(&u16_be(m_lock));
            c1.extend_from_slice(&[1, 0]);
        }
        c1.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        c1.extend_from_slice(&u16_be(f_la));
        c1.push(OP_INVOKEINTERFACE);
        c1.extend_from_slice(&u16_be(m_unlock));
        c1.extend_from_slice(&[1, 0]);
        c1.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        c1.extend_from_slice(&u16_be(f_lb));
        c1.push(OP_INVOKEINTERFACE);
        c1.extend_from_slice(&u16_be(m_lock));
        c1.extend_from_slice(&[1, 0]);
        c1.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        c1.extend_from_slice(&u16_be(f_lb));
        c1.push(OP_INVOKEINTERFACE);
        c1.extend_from_slice(&u16_be(m_unlock));
        c1.extend_from_slice(&[1, 0]);
        c1.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        c1.extend_from_slice(&u16_be(f_la));
        c1.push(OP_INVOKEINTERFACE);
        c1.extend_from_slice(&u16_be(m_unlock));
        c1.extend_from_slice(&[1, 0, OP_RETURN]);
        b.add_method(0x0001, "reentrantLockUnlockOrder", "()V".into(), 4, 1, c1, vec![]);

        // Opposite order B -> A for end-to-end LAOG cycle detection:
        let mut c_opp = vec![OP_ALOAD_0, OP_GETFIELD];
        c_opp.extend_from_slice(&u16_be(f_lb));
        c_opp.push(OP_INVOKEINTERFACE);
        c_opp.extend_from_slice(&u16_be(m_lock));
        c_opp.extend_from_slice(&[1, 0, OP_ALOAD_0, OP_GETFIELD]);
        c_opp.extend_from_slice(&u16_be(f_la));
        c_opp.push(OP_INVOKEINTERFACE);
        c_opp.extend_from_slice(&u16_be(m_lock));
        c_opp.extend_from_slice(&[1, 0, OP_ALOAD_0, OP_GETFIELD]);
        c_opp.extend_from_slice(&u16_be(f_la));
        c_opp.push(OP_INVOKEINTERFACE);
        c_opp.extend_from_slice(&u16_be(m_unlock));
        c_opp.extend_from_slice(&[1, 0, OP_ALOAD_0, OP_GETFIELD]);
        c_opp.extend_from_slice(&u16_be(f_lb));
        c_opp.push(OP_INVOKEINTERFACE);
        c_opp.extend_from_slice(&u16_be(m_unlock));
        c_opp.extend_from_slice(&[1, 0, OP_RETURN]);
        b.add_method(0x0001, "reverseOrderBA", "()V".into(), 4, 1, c_opp, vec![]);

        // 2. synchronized void reentrantMonitorExit():
        //    monitorenter(this); monitorexit(this); lockB.lock(); lockB.unlock();
        let mut c_mon = vec![
            OP_ALOAD_0,
            OP_MONITORENTER,
            OP_ALOAD_0,
            OP_MONITOREXIT,
            OP_ALOAD_0,
            OP_GETFIELD,
        ];
        c_mon.extend_from_slice(&u16_be(f_lb));
        c_mon.push(OP_INVOKEINTERFACE);
        c_mon.extend_from_slice(&u16_be(m_lock));
        c_mon.extend_from_slice(&[1, 0, OP_ALOAD_0, OP_GETFIELD]);
        c_mon.extend_from_slice(&u16_be(f_lb));
        c_mon.push(OP_INVOKEINTERFACE);
        c_mon.extend_from_slice(&u16_be(m_unlock));
        c_mon.extend_from_slice(&[1, 0, OP_RETURN]);
        b.add_method(
            0x0001 | ACC_SYNCHRONIZED,
            "reentrantMonitorExit",
            "()V".into(),
            4,
            1,
            c_mon,
            vec![],
        );

        // 3. reentrantTryLockThenUnlock():
        //    lockA.lock();
        //    if (lockA.tryLock()) { lockA.unlock(); }
        //    lockB.lock(); lockB.unlock(); lockA.unlock();
        //   bci 0:  aload_0; getfield lockA; invokeinterface lock (9 bytes -> bci 9)
        //   bci 9:  aload_0; getfield lockA; invokeinterface tryLock (9 bytes -> bci 18)
        //   bci 18: ifeq +12 -> bci 30
        //   bci 21: aload_0; getfield lockA; invokeinterface unlock (9 bytes -> bci 30)
        //   bci 30: aload_0; getfield lockB; lock(); lockB.unlock(); lockA.unlock(); return
        let mut c_try = vec![OP_ALOAD_0, OP_GETFIELD];
        c_try.extend_from_slice(&u16_be(f_la));
        c_try.push(OP_INVOKEINTERFACE);
        c_try.extend_from_slice(&u16_be(m_lock));
        c_try.extend_from_slice(&[1, 0, OP_ALOAD_0, OP_GETFIELD]);
        c_try.extend_from_slice(&u16_be(f_la));
        c_try.push(OP_INVOKEINTERFACE);
        c_try.extend_from_slice(&u16_be(m_try));
        c_try.extend_from_slice(&[1, 0, OP_IFEQ]);
        c_try.extend_from_slice(&12i16.to_be_bytes());
        c_try.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        c_try.extend_from_slice(&u16_be(f_la));
        c_try.push(OP_INVOKEINTERFACE);
        c_try.extend_from_slice(&u16_be(m_unlock));
        c_try.extend_from_slice(&[1, 0, OP_ALOAD_0, OP_GETFIELD]);
        c_try.extend_from_slice(&u16_be(f_lb));
        c_try.push(OP_INVOKEINTERFACE);
        c_try.extend_from_slice(&u16_be(m_lock));
        c_try.extend_from_slice(&[1, 0, OP_ALOAD_0, OP_GETFIELD]);
        c_try.extend_from_slice(&u16_be(f_lb));
        c_try.push(OP_INVOKEINTERFACE);
        c_try.extend_from_slice(&u16_be(m_unlock));
        c_try.extend_from_slice(&[1, 0, OP_ALOAD_0, OP_GETFIELD]);
        c_try.extend_from_slice(&u16_be(f_la));
        c_try.push(OP_INVOKEINTERFACE);
        c_try.extend_from_slice(&u16_be(m_unlock));
        c_try.extend_from_slice(&[1, 0, OP_RETURN]);
        b.add_method(0x0001, "reentrantTryLockThenUnlock", "()V".into(), 4, 1, c_try, vec![]);

        // 4. balancedSingleUnlock(): lockA.lock(); lockA.unlock(); lockB.lock(); lockB.unlock();
        let mut c_bal = vec![OP_ALOAD_0, OP_GETFIELD];
        c_bal.extend_from_slice(&u16_be(f_la));
        c_bal.push(OP_INVOKEINTERFACE);
        c_bal.extend_from_slice(&u16_be(m_lock));
        c_bal.extend_from_slice(&[1, 0, OP_ALOAD_0, OP_GETFIELD]);
        c_bal.extend_from_slice(&u16_be(f_la));
        c_bal.push(OP_INVOKEINTERFACE);
        c_bal.extend_from_slice(&u16_be(m_unlock));
        c_bal.extend_from_slice(&[1, 0, OP_ALOAD_0, OP_GETFIELD]);
        c_bal.extend_from_slice(&u16_be(f_lb));
        c_bal.push(OP_INVOKEINTERFACE);
        c_bal.extend_from_slice(&u16_be(m_lock));
        c_bal.extend_from_slice(&[1, 0, OP_ALOAD_0, OP_GETFIELD]);
        c_bal.extend_from_slice(&u16_be(f_lb));
        c_bal.push(OP_INVOKEINTERFACE);
        c_bal.extend_from_slice(&u16_be(m_unlock));
        c_bal.extend_from_slice(&[1, 0, OP_RETURN]);
        b.add_method(0x0001, "balancedSingleUnlock", "()V".into(), 4, 1, c_bal, vec![]);

        let bytes = b.build();
        let cv = parse_class(&bytes).unwrap();
        let classes = [cv];
        let prog = ProgramIndex::build(&classes);
        let lock_a = LockId::Field(
            "com/example/ReentrantLocks".into(),
            "lockA".into(),
            "Ljava/util/concurrent/locks/Lock;".into(),
        );
        let lock_b = LockId::Field(
            "com/example/ReentrantLocks".into(),
            "lockB".into(),
            "Ljava/util/concurrent/locks/Lock;".into(),
        );
        let this_lock = LockId::This("com/example/ReentrantLocks".into());

        for (mname, expected_outer) in [
            ("reentrantLockUnlockOrder", &lock_a),
            ("reentrantMonitorExit", &this_lock),
            ("reentrantTryLockThenUnlock", &lock_a),
        ] {
            let m = classes[0].methods.iter().find(|m| m.name == mname).unwrap();
            let am = analyze_method_for_detectors(&prog, &classes[0], m, m.code.as_ref().unwrap())
                .unwrap();
            let lb_acq = am
                .lock_acquires
                .iter()
                .find(|a| a.lock == lock_b)
                .unwrap_or_else(|| panic!("{mname} missing lockB acquire"));
            assert!(
                lb_acq.held_before.contains(expected_outer),
                "{mname}: partial unlock/monitorexit must keep {expected_outer:?} in may_held_locks; got {:?}",
                lb_acq.held_before
            );
        }

        let m_bal = classes[0]
            .methods
            .iter()
            .find(|m| m.name == "balancedSingleUnlock")
            .unwrap();
        let am_bal =
            analyze_method_for_detectors(&prog, &classes[0], m_bal, m_bal.code.as_ref().unwrap())
                .unwrap();
        let lb_bal = am_bal
            .lock_acquires
            .iter()
            .find(|a| a.lock == lock_b)
            .unwrap();
        assert!(
            lb_bal.held_before.is_empty(),
            "balanced single unlock must remove lockA when hold count reaches 0: {:?}",
            lb_bal.held_before
        );

        let findings = run_concurrency_detectors(&classes).unwrap();
        assert!(
            findings
                .iter()
                .any(|f| f.kind == ConcurrencyBugKind::LockAcquisitionOrderCycle),
            "reentrant outer lockA -> lockB vs reverseOrderBA must report LockAcquisitionOrderCycle: {findings:#?}"
        );
    }

    #[test]
    fn t_stat_01_may_held_inner_lock_does_not_suppress_outer_to_inner_edges() {
        let lock_desc = "Ljava/util/concurrent/locks/Lock;";
        let emit_lock_call = |code: &mut Vec<u8>, field_ref: u16, method_ref: u16| {
            code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
            code.extend_from_slice(&u16_be(field_ref));
            code.push(OP_INVOKEINTERFACE);
            code.extend_from_slice(&u16_be(method_ref));
            code.extend_from_slice(&[1, 0]);
        };

        // 1. Intra-method after uninspected tryLock():
        //    lockA.lock(); lockB.tryLock(); pop; lockB.lock(); lockB.unlock(); lockA.unlock();
        //    vs reverseOrderBA(): lockB.lock(); lockA.lock(); lockA.unlock(); lockB.unlock();
        let mut b1 = MiniClassBuilder::new("com/example/MayHeldIntra", "java/lang/Object");
        b1.add_field(0x0002 | ACC_FINAL, "lockA", lock_desc);
        b1.add_field(0x0002 | ACC_FINAL, "lockB", lock_desc);
        let f_la1 = b1.fieldref("com/example/MayHeldIntra", "lockA", lock_desc);
        let f_lb1 = b1.fieldref("com/example/MayHeldIntra", "lockB", lock_desc);
        let m_lock1 = b1.iface_methodref("java/util/concurrent/locks/Lock", "lock", "()V");
        let m_try1 = b1.iface_methodref("java/util/concurrent/locks/Lock", "tryLock", "()Z");
        let m_unlock1 = b1.iface_methodref("java/util/concurrent/locks/Lock", "unlock", "()V");

        let mut c_intra = Vec::new();
        emit_lock_call(&mut c_intra, f_la1, m_lock1);
        emit_lock_call(&mut c_intra, f_lb1, m_try1);
        c_intra.push(OP_POP);
        emit_lock_call(&mut c_intra, f_lb1, m_lock1);
        emit_lock_call(&mut c_intra, f_lb1, m_unlock1);
        emit_lock_call(&mut c_intra, f_la1, m_unlock1);
        c_intra.push(OP_RETURN);
        b1.add_method(0x0001, "tryBThenAcquireAB", "()V".into(), 4, 1, c_intra, vec![]);

        let mut c_rev1 = Vec::new();
        emit_lock_call(&mut c_rev1, f_lb1, m_lock1);
        emit_lock_call(&mut c_rev1, f_la1, m_lock1);
        emit_lock_call(&mut c_rev1, f_la1, m_unlock1);
        emit_lock_call(&mut c_rev1, f_lb1, m_unlock1);
        c_rev1.push(OP_RETURN);
        b1.add_method(0x0001, "reverseOrderBA", "()V".into(), 4, 1, c_rev1, vec![]);

        let bytes1 = b1.build();
        let cv1 = parse_class(&bytes1).unwrap();
        let classes1 = [cv1];
        let prog1 = ProgramIndex::build(&classes1);
        let lock_a1 = LockId::Field("com/example/MayHeldIntra".into(), "lockA".into(), lock_desc.into());
        let lock_b1 = LockId::Field("com/example/MayHeldIntra".into(), "lockB".into(), lock_desc.into());
        let m_intra = classes1[0].methods.iter().find(|m| m.name == "tryBThenAcquireAB").unwrap();
        let am_intra =
            analyze_method_for_detectors(&prog1, &classes1[0], m_intra, m_intra.code.as_ref().unwrap())
                .unwrap();
        let lb_acq1 = am_intra
            .lock_acquires
            .iter()
            .find(|a| a.lock == lock_b1)
            .unwrap();
        assert!(lb_acq1.held_before.contains(&lock_a1));
        assert!(lb_acq1.held_before.contains(&lock_b1));
        assert_eq!(lb_acq1.must_held_before, vec![lock_a1.clone()]);

        let findings1 = run_concurrency_detectors(&classes1).unwrap();
        assert!(
            findings1
                .iter()
                .any(|f| f.kind == ConcurrencyBugKind::LockAcquisitionOrderCycle),
            "may-held lockB after tryLock must NOT suppress A -> B cycle: {findings1:#?}"
        );

        // 2. Branched conditional lock + interprocedural call:
        //    if (flag) { lockB.lock(); }
        //    // merge: may_held = [lockB], must_held = []
        //    lockA.lock(); helperLocksB(); lockA.unlock();
        //    Wait: `if (flag) lockB.lock();` creates B -> A at `lockA.lock()` AND A -> B at `helperLocksB()`,
        //    forming a self-contained cycle ONLY if `helperLocksB()` is not suppressed by may-held lockB!
        let mut b2 = MiniClassBuilder::new("com/example/MayHeldInterproc", "java/lang/Object");
        b2.add_field(0x0002 | ACC_FINAL, "lockA", lock_desc);
        b2.add_field(0x0002 | ACC_FINAL, "lockB", lock_desc);
        let f_la2 = b2.fieldref("com/example/MayHeldInterproc", "lockA", lock_desc);
        let f_lb2 = b2.fieldref("com/example/MayHeldInterproc", "lockB", lock_desc);
        let m_lock2 = b2.iface_methodref("java/util/concurrent/locks/Lock", "lock", "()V");
        let m_unlock2 = b2.iface_methodref("java/util/concurrent/locks/Lock", "unlock", "()V");
        let m_helper = b2.methodref("com/example/MayHeldInterproc", "helperLocksB", "()V");

        let mut c_helper = Vec::new();
        emit_lock_call(&mut c_helper, f_lb2, m_lock2);
        emit_lock_call(&mut c_helper, f_lb2, m_unlock2);
        c_helper.push(OP_RETURN);
        b2.add_method(0x0002, "helperLocksB", "()V".into(), 3, 1, c_helper, vec![]);

        // bci 0: iload_1 (0x1b)
        // bci 1: ifeq +12 -> bci 13 (skip lockB.lock())
        // bci 4: aload_0; getfield lockB; invokeinterface lock (9 bytes -> bci 13)
        // bci 13: lockA.lock(); this.helperLocksB(); lockA.unlock(); return
        let mut c_branch = vec![0x1b, OP_IFEQ];
        c_branch.extend_from_slice(&12i16.to_be_bytes());
        emit_lock_call(&mut c_branch, f_lb2, m_lock2);
        emit_lock_call(&mut c_branch, f_la2, m_lock2);
        c_branch.push(OP_ALOAD_0);
        c_branch.push(OP_INVOKEVIRTUAL);
        c_branch.extend_from_slice(&u16_be(m_helper));
        emit_lock_call(&mut c_branch, f_la2, m_unlock2);
        c_branch.push(OP_RETURN);
        b2.add_method(0x0001, "branchThenCallHelper", "(Z)V".into(), 4, 2, c_branch, vec![]);

        let bytes2 = b2.build();
        let cv2 = parse_class(&bytes2).unwrap();
        let findings2 = run_concurrency_detectors(&[cv2]).unwrap();
        assert!(
            findings2
                .iter()
                .any(|f| f.kind == ConcurrencyBugKind::LockAcquisitionOrderCycle),
            "interprocedural call to helperLocksB with may-held lockB must emit A -> B and detect cycle: {findings2:#?}"
        );

        // 3. Negative case: when lockB IS definitely held (must_held_locks), reentrant lockB.lock() and
        //    helperLocksB() MUST still be suppressed (no spurious B <-> A self/reentrant cycle).
        let mut b3 = MiniClassBuilder::new("com/example/MustHeldReentrant", "java/lang/Object");
        b3.add_field(0x0002 | ACC_FINAL, "lockA", lock_desc);
        b3.add_field(0x0002 | ACC_FINAL, "lockB", lock_desc);
        let f_la3 = b3.fieldref("com/example/MustHeldReentrant", "lockA", lock_desc);
        let f_lb3 = b3.fieldref("com/example/MustHeldReentrant", "lockB", lock_desc);
        let m_lock3 = b3.iface_methodref("java/util/concurrent/locks/Lock", "lock", "()V");
        let m_unlock3 = b3.iface_methodref("java/util/concurrent/locks/Lock", "unlock", "()V");
        let m_helper3 = b3.methodref("com/example/MustHeldReentrant", "helperLocksB", "()V");

        let mut c_helper3 = Vec::new();
        emit_lock_call(&mut c_helper3, f_lb3, m_lock3);
        emit_lock_call(&mut c_helper3, f_lb3, m_unlock3);
        c_helper3.push(OP_RETURN);
        b3.add_method(0x0002, "helperLocksB", "()V".into(), 3, 1, c_helper3, vec![]);

        // lockB.lock(); lockA.lock(); lockB.lock(); lockB.unlock(); helperLocksB(); lockA.unlock(); lockB.unlock();
        let mut c_reent = Vec::new();
        emit_lock_call(&mut c_reent, f_lb3, m_lock3);
        emit_lock_call(&mut c_reent, f_la3, m_lock3);
        emit_lock_call(&mut c_reent, f_lb3, m_lock3);
        emit_lock_call(&mut c_reent, f_lb3, m_unlock3);
        c_reent.push(OP_ALOAD_0);
        c_reent.push(OP_INVOKEVIRTUAL);
        c_reent.extend_from_slice(&u16_be(m_helper3));
        emit_lock_call(&mut c_reent, f_la3, m_unlock3);
        emit_lock_call(&mut c_reent, f_lb3, m_unlock3);
        c_reent.push(OP_RETURN);
        b3.add_method(0x0001, "reentrantMustHeld", "()V".into(), 4, 1, c_reent, vec![]);

        let bytes3 = b3.build();
        let cv3 = parse_class(&bytes3).unwrap();
        let findings3 = run_concurrency_detectors(&[cv3]).unwrap();
        assert!(
            !findings3
                .iter()
                .any(|f| f.kind == ConcurrencyBugKind::LockAcquisitionOrderCycle),
            "definitely-held inner lockB must remain suppressed as reentrant: {findings3:#?}"
        );
    }

    #[test]
    fn ag_stat_11_concurrent_map_conditional_replace_and_remove_not_flagged_as_cta() {
        let cmap_ty = "java/util/concurrent/ConcurrentMap";
        let map_field_desc = "Ljava/util/concurrent/ConcurrentMap;";
        let get_desc = "(Ljava/lang/Object;)Ljava/lang/Object;";
        let ck_desc = "(Ljava/lang/Object;)Z";
        let replace3_desc = "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)Z";
        let replace2_desc = "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;";
        let remove2_desc = "(Ljava/lang/Object;Ljava/lang/Object;)Z";
        let remove1_desc = "(Ljava/lang/Object;)Ljava/lang/Object;";

        // 1. Negative: `val = map.get(k); if (val != null) map.replace(k, val, newVal)` -> 0 findings.
        let mut b_rep3 = MiniClassBuilder::new("com/example/SafeCmapReplace3", "java/lang/Object");
        b_rep3.add_field(0x0002 | ACC_FINAL, "cache", map_field_desc);
        let f = b_rep3.fieldref("com/example/SafeCmapReplace3", "cache", map_field_desc);
        let m_get = b_rep3.iface_methodref(cmap_ty, "get", get_desc);
        let m_rep3 = b_rep3.iface_methodref(cmap_ty, "replace", replace3_desc);
        // 0: aload_0; 1: getfield; 4: aload_1; 5: invokeinterface get(5) -> 10: astore_3 (0x4e)
        // 11: aload_3(0x2d); 12: ifnull +14 (-> 26); 15: aload_0; 16: getfield; 19: aload_1; 20: aload_3; 21: aload_2; 22: invokeinterface replace3(5) -> 27: pop(0x57); 28: return
        // wait: recalculating offsets cleanly:
        // 0: aload_0(1) 1: getfield(3) 4: aload_1(1) 5: invokeinterface get(5) 10: astore_3(1)
        // 11: aload_3(1) 12: ifnull +18 (-> 30)(3)
        // 15: aload_0(1) 16: getfield(3) 19: aload_1(1) 20: aload_3(1) 21: aload_2(1) 22: invokeinterface replace3(5) 27: pop(1)
        // 28: return(1) -- wait make 12: ifnull +16 (-> 28)!
        let mut c_rep3 = vec![OP_ALOAD_0, OP_GETFIELD];
        c_rep3.extend_from_slice(&u16_be(f));
        c_rep3.extend_from_slice(&[OP_ALOAD_1, OP_INVOKEINTERFACE]);
        c_rep3.extend_from_slice(&u16_be(m_get));
        c_rep3.extend_from_slice(&[2, 0, 0x4E, 0x2D, OP_IFNULL]);
        c_rep3.extend_from_slice(&16i16.to_be_bytes());
        c_rep3.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        c_rep3.extend_from_slice(&u16_be(f));
        c_rep3.extend_from_slice(&[OP_ALOAD_1, 0x2D, OP_ALOAD_2, OP_INVOKEINTERFACE]);
        c_rep3.extend_from_slice(&u16_be(m_rep3));
        c_rep3.extend_from_slice(&[4, 0, OP_POP, OP_RETURN]);
        b_rep3.add_method(
            0x0001,
            "safeReplace",
            "(Ljava/lang/Object;Ljava/lang/Object;)V".into(),
            5,
            4,
            c_rep3,
            vec![],
        );
        let bytes_rep3 = b_rep3.build();
        assert!(
            run_concurrency_detectors(&[parse_class(&bytes_rep3).unwrap()])
                .unwrap()
                .is_empty(),
            "3-arg ConcurrentMap.replace(K,V,V) must not be flagged as CTA"
        );

        // 2. Negative: `val = map.get(k); if (val != null) map.remove(k, val)` -> 0 findings.
        let mut b_rem2 = MiniClassBuilder::new("com/example/SafeCmapRemove2", "java/lang/Object");
        b_rem2.add_field(0x0002 | ACC_FINAL, "cache", map_field_desc);
        let f2 = b_rem2.fieldref("com/example/SafeCmapRemove2", "cache", map_field_desc);
        let m_get2 = b_rem2.iface_methodref(cmap_ty, "get", get_desc);
        let m_rem2 = b_rem2.iface_methodref(cmap_ty, "remove", remove2_desc);
        // 0: aload_0 1: getfield 4: aload_1 5: invokeinterface get(5) 10: astore_2(0x4D)
        // 11: aload_2(0x2C) 12: ifnull +15 (-> 27)
        // 15: aload_0 16: getfield 19: aload_1 20: aload_2(0x2C) 21: invokeinterface remove2(5) 26: pop 27: return
        let mut c_rem2 = vec![OP_ALOAD_0, OP_GETFIELD];
        c_rem2.extend_from_slice(&u16_be(f2));
        c_rem2.extend_from_slice(&[OP_ALOAD_1, OP_INVOKEINTERFACE]);
        c_rem2.extend_from_slice(&u16_be(m_get2));
        c_rem2.extend_from_slice(&[2, 0, 0x4D, 0x2C, OP_IFNULL]);
        c_rem2.extend_from_slice(&15i16.to_be_bytes());
        c_rem2.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        c_rem2.extend_from_slice(&u16_be(f2));
        c_rem2.extend_from_slice(&[OP_ALOAD_1, 0x2C, OP_INVOKEINTERFACE]);
        c_rem2.extend_from_slice(&u16_be(m_rem2));
        c_rem2.extend_from_slice(&[3, 0, OP_POP, OP_RETURN]);
        b_rem2.add_method(
            0x0001,
            "safeRemove",
            "(Ljava/lang/Object;)V".into(),
            4,
            3,
            c_rem2,
            vec![],
        );
        let bytes_rem2 = b_rem2.build();
        assert!(
            run_concurrency_detectors(&[parse_class(&bytes_rem2).unwrap()])
                .unwrap()
                .is_empty(),
            "2-arg ConcurrentMap.remove(K,V) must not be flagged as CTA"
        );

        // 3. Positive: `val = map.get(k); map.replace(k, val)` (2-arg unconditional get-then-replace) -> 1 finding.
        let mut b_rep2 = MiniClassBuilder::new("com/example/BadCmapReplace2", "java/lang/Object");
        b_rep2.add_field(0x0002 | ACC_FINAL, "cache", map_field_desc);
        let f3 = b_rep2.fieldref("com/example/BadCmapReplace2", "cache", map_field_desc);
        let m_get3 = b_rep2.iface_methodref(cmap_ty, "get", get_desc);
        let m_rep2 = b_rep2.iface_methodref(cmap_ty, "replace", replace2_desc);
        let mut c_rep2 = vec![OP_ALOAD_0, OP_GETFIELD];
        c_rep2.extend_from_slice(&u16_be(f3));
        c_rep2.extend_from_slice(&[OP_ALOAD_1, OP_INVOKEINTERFACE]);
        c_rep2.extend_from_slice(&u16_be(m_get3));
        c_rep2.extend_from_slice(&[2, 0, 0x4D, OP_ALOAD_0, OP_GETFIELD]); // astore_2
        c_rep2.extend_from_slice(&u16_be(f3));
        c_rep2.extend_from_slice(&[OP_ALOAD_1, 0x2C, OP_INVOKEINTERFACE]); // aload_2
        c_rep2.extend_from_slice(&u16_be(m_rep2));
        c_rep2.extend_from_slice(&[3, 0, OP_POP, OP_RETURN]);
        b_rep2.add_method(
            0x0001,
            "badReplace",
            "(Ljava/lang/Object;)V".into(),
            4,
            3,
            c_rep2,
            vec![],
        );
        let rep2_findings =
            run_concurrency_detectors(&[parse_class(&b_rep2.build()).unwrap()]).unwrap();
        assert_eq!(rep2_findings.len(), 1);
        assert_eq!(
            rep2_findings[0].kind,
            ConcurrencyBugKind::UnsynchronizedCheckThenAct
        );

        // 4. Positive: `if (map.containsKey(k)) map.remove(k)` (1-arg unconditional remove) -> 1 finding.
        let mut b_rem1 = MiniClassBuilder::new("com/example/BadCmapRemove1", "java/lang/Object");
        b_rem1.add_field(0x0002 | ACC_FINAL, "cache", map_field_desc);
        let f4 = b_rem1.fieldref("com/example/BadCmapRemove1", "cache", map_field_desc);
        let m_ck = b_rem1.iface_methodref(cmap_ty, "containsKey", ck_desc);
        let m_rem1 = b_rem1.iface_methodref(cmap_ty, "remove", remove1_desc);
        // 0: aload_0 1: getfield 4: aload_1 5: invokeinterface containsKey(5)
        // 10: ifeq +14 (-> 24)
        // 13: aload_0 14: getfield 17: aload_1 18: invokeinterface remove1(5) 23: pop 24: return
        let mut c_rem1 = vec![OP_ALOAD_0, OP_GETFIELD];
        c_rem1.extend_from_slice(&u16_be(f4));
        c_rem1.extend_from_slice(&[OP_ALOAD_1, OP_INVOKEINTERFACE]);
        c_rem1.extend_from_slice(&u16_be(m_ck));
        c_rem1.extend_from_slice(&[2, 0, OP_IFEQ]);
        c_rem1.extend_from_slice(&14i16.to_be_bytes());
        c_rem1.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
        c_rem1.extend_from_slice(&u16_be(f4));
        c_rem1.extend_from_slice(&[OP_ALOAD_1, OP_INVOKEINTERFACE]);
        c_rem1.extend_from_slice(&u16_be(m_rem1));
        c_rem1.extend_from_slice(&[2, 0, OP_POP, OP_RETURN]);
        b_rem1.add_method(
            0x0001,
            "badRemove",
            "(Ljava/lang/Object;)V".into(),
            3,
            2,
            c_rem1,
            vec![],
        );
        let rem1_findings =
            run_concurrency_detectors(&[parse_class(&b_rem1.build()).unwrap()]).unwrap();
        assert_eq!(rem1_findings.len(), 1);
        assert_eq!(
            rem1_findings[0].kind,
            ConcurrencyBugKind::UnsynchronizedCheckThenAct
        );
    }

    #[test]
    fn ag_stat_12_get_and_set_guard_models_previous_value_polarity() {
        fn build_atomic_bool_guard_case(cls: &str, branch_op: u8, early_return: bool) -> Vec<u8> {
            let mut b = MiniClassBuilder::new(cls, "java/lang/Object");
            b.add_field(
                0x0002 | ACC_FINAL,
                "flag",
                "Ljava/util/concurrent/atomic/AtomicBoolean;",
            );
            b.add_field(0x0002 | ACC_VOLATILE, "done", "Z");
            let f_flag = b.fieldref(cls, "flag", "Ljava/util/concurrent/atomic/AtomicBoolean;");
            let f_done = b.fieldref(cls, "done", "Z");
            let m_gas = b.methodref("java/util/concurrent/atomic/AtomicBoolean", "getAndSet", "(Z)Z");

            let mut code = vec![OP_ALOAD_0, OP_GETFIELD];
            code.extend_from_slice(&u16_be(f_flag));
            code.extend_from_slice(&[0x04, OP_INVOKEVIRTUAL]); // iconst_1 (true)
            code.extend_from_slice(&u16_be(m_gas));
            code.push(branch_op);
            if early_return {
                // branch_op -> +4 skips `return` into CTA on `done`
                code.extend_from_slice(&4i16.to_be_bytes());
                code.push(OP_RETURN);
            } else {
                // branch_op -> +15 skips CTA on `done`
                code.extend_from_slice(&15i16.to_be_bytes());
            }
            code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
            code.extend_from_slice(&u16_be(f_done));
            code.push(OP_IFNE);
            code.extend_from_slice(&8i16.to_be_bytes());
            code.extend_from_slice(&[OP_ALOAD_0, 0x04, OP_PUTFIELD]);
            code.extend_from_slice(&u16_be(f_done));
            code.push(OP_RETURN);
            b.add_method(0x0001, "run", "()V".into(), 3, 1, code, vec![]);
            b.build()
        }

        // Valid `if (!flag.getAndSet(true)) { ... }` (prev == false == 0 falls through) -> suppressed.
        let safe_block = build_atomic_bool_guard_case("com/example/SafeGasBlock", OP_IFNE, false);
        assert!(
            run_concurrency_detectors(&[parse_class(&safe_block).unwrap()])
                .unwrap()
                .is_empty(),
            "valid `!flag.getAndSet(true)` guard must suppress CTA"
        );

        // Valid `if (flag.getAndSet(true)) return; ...` (prev == false == 0 jumps past return) -> suppressed.
        let safe_early = build_atomic_bool_guard_case("com/example/SafeGasEarly", OP_IFEQ, true);
        assert!(
            run_concurrency_detectors(&[parse_class(&safe_early).unwrap()])
                .unwrap()
                .is_empty(),
            "valid `if (flag.getAndSet(true)) return;` guard must suppress CTA"
        );

        // Inverted `if (flag.getAndSet(true)) { ... }` (loser branch protected!) -> MUST report CTA.
        let bad_block = build_atomic_bool_guard_case("com/example/BadGasBlock", OP_IFEQ, false);
        let bad_block_findings =
            run_concurrency_detectors(&[parse_class(&bad_block).unwrap()]).unwrap();
        assert_eq!(bad_block_findings.len(), 1);
        assert_eq!(
            bad_block_findings[0].kind,
            ConcurrencyBugKind::UnsynchronizedCheckThenAct
        );

        // Inverted `if (!flag.getAndSet(true)) return; ...` (winner returns, losers continue!) -> MUST report CTA.
        let bad_early = build_atomic_bool_guard_case("com/example/BadGasEarly", OP_IFNE, true);
        let bad_early_findings =
            run_concurrency_detectors(&[parse_class(&bad_early).unwrap()]).unwrap();
        assert_eq!(bad_early_findings.len(), 1);
        assert_eq!(
            bad_early_findings[0].kind,
            ConcurrencyBugKind::UnsynchronizedCheckThenAct
        );

        // AtomicReference.getAndSet(null) vs getAndSet(new Object()).
        fn build_atomic_ref_case(cls: &str, pass_null: bool, branch_op: u8) -> Vec<u8> {
            let mut b = MiniClassBuilder::new(cls, "java/lang/Object");
            b.add_field(
                0x0002 | ACC_FINAL,
                "token",
                "Ljava/util/concurrent/atomic/AtomicReference;",
            );
            b.add_field(0x0002 | ACC_VOLATILE, "done", "Z");
            let f_tok = b.fieldref(
                cls,
                "token",
                "Ljava/util/concurrent/atomic/AtomicReference;",
            );
            let f_done = b.fieldref(cls, "done", "Z");
            let m_gas = b.methodref(
                "java/util/concurrent/atomic/AtomicReference",
                "getAndSet",
                "(Ljava/lang/Object;)Ljava/lang/Object;",
            );
            let obj_cls = b.class("java/lang/Object");
            let obj_init = b.methodref("java/lang/Object", "<init>", "()V");

            let mut code = vec![OP_ALOAD_0, OP_GETFIELD];
            code.extend_from_slice(&u16_be(f_tok));
            if pass_null {
                code.push(OP_ACONST_NULL);
            } else {
                code.push(OP_NEW);
                code.extend_from_slice(&u16_be(obj_cls));
                code.push(OP_DUP);
                code.push(OP_INVOKESPECIAL);
                code.extend_from_slice(&u16_be(obj_init));
            }
            code.push(OP_INVOKEVIRTUAL);
            code.extend_from_slice(&u16_be(m_gas));
            code.push(branch_op);
            code.extend_from_slice(&15i16.to_be_bytes());
            code.extend_from_slice(&[OP_ALOAD_0, OP_GETFIELD]);
            code.extend_from_slice(&u16_be(f_done));
            code.push(OP_IFNE);
            code.extend_from_slice(&8i16.to_be_bytes());
            code.extend_from_slice(&[OP_ALOAD_0, 0x04, OP_PUTFIELD]);
            code.extend_from_slice(&u16_be(f_done));
            code.push(OP_RETURN);
            b.add_method(0x0001, "run", "()V".into(), 4, 1, code, vec![]);
            b.build()
        }

        // `if (token.getAndSet(null) != null) { ... }` (`ifnull` skips non-winner) -> suppressed.
        let safe_ref_null =
            build_atomic_ref_case("com/example/SafeRefNull", true, OP_IFNULL);
        assert!(
            run_concurrency_detectors(&[parse_class(&safe_ref_null).unwrap()])
                .unwrap()
                .is_empty()
        );
        // Inverted `if (token.getAndSet(null) == null) { ... }` (`ifnonnull`) -> reports CTA.
        let bad_ref_null =
            build_atomic_ref_case("com/example/BadRefNull", true, OP_IFNONNULL);
        assert_eq!(
            run_concurrency_detectors(&[parse_class(&bad_ref_null).unwrap()])
                .unwrap()
                .len(),
            1
        );

        // `if (token.getAndSet(new Object()) == null) { ... }` (`ifnonnull` skips non-winner) -> suppressed.
        let safe_ref_obj =
            build_atomic_ref_case("com/example/SafeRefObj", false, OP_IFNONNULL);
        assert!(
            run_concurrency_detectors(&[parse_class(&safe_ref_obj).unwrap()])
                .unwrap()
                .is_empty()
        );
        // Inverted `if (token.getAndSet(new Object()) != null) { ... }` (`ifnull`) -> reports CTA.
        let bad_ref_obj =
            build_atomic_ref_case("com/example/BadRefObj", false, OP_IFNULL);
        assert_eq!(
            run_concurrency_detectors(&[parse_class(&bad_ref_obj).unwrap()])
                .unwrap()
                .len(),
            1
        );
    }
}
