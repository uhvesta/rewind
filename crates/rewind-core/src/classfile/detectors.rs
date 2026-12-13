use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use super::parser::{
    ClassView, CodeView, Instruction, MethodView, Operand, ACC_FINAL, ACC_PRIVATE, ACC_STATIC,
    ACC_SYNCHRONIZED, ACC_SYNTHETIC, ACC_VOLATILE,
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

fn is_fence_or_atomic_call(owner: &str, name: &str) -> bool {
    if owner.starts_with("java/util/concurrent/atomic/")
        || owner == "java/lang/invoke/VarHandle"
        || owner == "sun/misc/Unsafe"
        || owner == "jdk/internal/misc/Unsafe"
    {
        return true;
    }
    // Wait/park/sleep synchronization barriers are not pure volatile spin loops.
    (owner == "java/lang/Object" && matches!(name, "wait" | "notify" | "notifyAll"))
        || (owner == "java/util/concurrent/locks/LockSupport"
            && matches!(name, "park" | "parkNanos" | "parkUntil" | "unpark"))
}

fn is_collection_cta_read(owner: &str, name: &str) -> bool {
    (owner.ends_with("Map")
        || owner.ends_with("Set")
        || owner.ends_with("List")
        || owner.ends_with("Queue")
        || owner.ends_with("Collection"))
        && matches!(name, "containsKey" | "get" | "isEmpty" | "contains")
}

fn is_collection_cta_write(owner: &str, name: &str) -> bool {
    (owner.ends_with("Map")
        || owner.ends_with("Set")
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

/// Atomic compare-and-set style calls whose boolean/previous-value result elects one winner.
fn is_cas_call(owner: &str, name: &str) -> bool {
    (owner.starts_with("java/util/concurrent/atomic/")
        && matches!(
            name,
            "compareAndSet"
                | "weakCompareAndSet"
                | "weakCompareAndSetVolatile"
                | "weakCompareAndSetPlain"
                | "getAndSet"
        ))
        || (owner == "java/lang/invoke/VarHandle" && name == "compareAndSet")
}

// ---------------------------------------------------------------------------
// Program index
// ---------------------------------------------------------------------------

struct ProgramIndex<'a> {
    class_map: HashMap<String, &'a ClassView<'a>>,
    subclasses: HashMap<String, Vec<String>>,
    field_flags: HashMap<(String, String), (u16, String)>,
    fields_written_outside_init: HashSet<(String, String)>,
    /// Types a field is initialized with in its declaring class's `<init>`/`<clinit>`
    /// (`new T(..)` -> `T`, `factory(..)` -> the factory's declared return type).
    field_init_types: HashMap<(String, String), Vec<String>>,
    /// Fields annotated `@GuardedBy` (any package).
    guarded_by_fields: HashSet<(String, String)>,
    /// Program classes that are `java.util.concurrent.locks.Lock`s through their superclass /
    /// interface chain (e.g. Guava `LocalCache$Segment extends ReentrantLock`).
    lock_types: HashSet<String>,
}

impl<'a> ProgramIndex<'a> {
    fn build(classes: &'a [ClassView<'a>]) -> Self {
        let mut class_map = HashMap::new();
        let mut subclasses: HashMap<String, Vec<String>> = HashMap::new();
        let mut field_flags = HashMap::new();
        let mut guarded_by_fields = HashSet::new();

        for cv in classes {
            let cls = s(&cv.this_class).to_string();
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
                field_flags.insert(
                    (cls.clone(), s(&f.name).to_string()),
                    (f.access_flags, s(&f.descriptor).to_string()),
                );
                if f.annotations.iter().any(|a| a.descriptor.ends_with("GuardedBy;")) {
                    guarded_by_fields.insert((cls.clone(), s(&f.name).to_string()));
                }
            }
        }

        let mut fields_written_outside_init = HashSet::new();
        let mut field_init_types: HashMap<(String, String), Vec<String>> = HashMap::new();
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
                    let Some((owner, name, _)) = field_ref_target(cv, insn) else {
                        continue;
                    };
                    if !is_init {
                        fields_written_outside_init.insert((owner, name));
                        continue;
                    }
                    // `this.f = new T(..)` / `F = factory(..)`: the value comes straight from the
                    // preceding constructor or factory call (javac shape).
                    if owner != cls || idx == 0 || !is_invoke(insns[idx - 1].opcode) {
                        continue;
                    }
                    if insns[idx - 1].opcode == OP_INVOKEDYNAMIC {
                        if let Some(c_desc) = invoke_dynamic_descriptor(cv, &insns[idx - 1]) {
                            let ret = c_desc.rsplit(')').next().unwrap_or("V");
                            let ty = ret.trim_start_matches('L').trim_end_matches(';').to_string();
                            field_init_types.entry((owner, name)).or_default().push(ty);
                        }
                    } else if let Some((c_owner, c_name, c_desc)) =
                        invoke_target(cv, &insns[idx - 1])
                    {
                        let ty = if c_name == "<init>" {
                            c_owner
                        } else {
                            let ret = c_desc.rsplit(')').next().unwrap_or("V");
                            ret.trim_start_matches('L').trim_end_matches(';').to_string()
                        };
                        field_init_types.entry((owner, name)).or_default().push(ty);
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
            subclasses,
            field_flags,
            fields_written_outside_init,
            field_init_types,
            guarded_by_fields,
            lock_types,
        }
    }

    fn is_lock_type(&self, owner: &str) -> bool {
        is_lock_owner(owner) || self.lock_types.contains(owner)
    }

    /// `lock`/`lockInterruptibly`/`tryLock` on a `Lock` (including program subclasses that
    /// inherit them, invoked through the subclass as owner), plus `StampedLock` acquire methods.
    fn is_lock_acquire(&self, owner: &str, name: &str) -> bool {
        if owner == "java/util/concurrent/locks/StampedLock" {
            return matches!(name, "readLock" | "writeLock" | "tryReadLock" | "tryWriteLock");
        }
        matches!(name, "lock" | "lockInterruptibly" | "tryLock") && self.is_lock_type(owner)
    }

    fn is_lock_release(&self, owner: &str, name: &str) -> bool {
        if owner == "java/util/concurrent/locks/StampedLock" {
            return matches!(name, "unlock" | "unlockRead" | "unlockWrite");
        }
        name == "unlock" && self.is_lock_type(owner)
    }

    /// Declaring class, access flags and descriptor of a field, resolved through superclasses.
    fn resolve_field(&self, owner: &str, name: &str) -> Option<(String, u16, &str)> {
        let (decl, flags) = self.resolve_field_flags(owner, name)?;
        let desc = self
            .field_flags
            .get(&(decl.clone(), name.to_string()))
            .map(|(_, d)| d.as_str())?;
        Some((decl, flags, desc))
    }

    /// True when the field's declared type, or a type it is initialized with in its declaring
    /// class's constructor / static initializer, is a `java.util.concurrent` collection: the
    /// author expects concurrent access, so a non-atomic compound operation on it is a bug.
    fn is_concurrent_collection_field(&self, owner: &str, name: &str) -> bool {
        let Some((decl, _, desc)) = self.resolve_field(owner, name) else {
            return false;
        };
        is_concurrent_collection_type(desc.trim_start_matches('L').trim_end_matches(';'))
            || self
                .field_init_types
                .get(&(decl, name.to_string()))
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

    fn resolve_field_flags(&self, owner: &str, name: &str) -> Option<(String, u16)> {
        let mut cur = owner.to_string();
        let mut seen = HashSet::new();
        while seen.insert(cur.clone()) {
            if let Some(&(flags, _)) = self.field_flags.get(&(cur.clone(), name.to_string())) {
                return Some((cur, flags));
            }
            if let Some(cv) = self.class_map.get(&cur) {
                if let Some(sup) = cv.super_class.as_deref() {
                    cur = sup.to_string();
                    continue;
                }
            }
            break;
        }
        None
    }

    fn is_field_written_outside_init(&self, owner: &str, name: &str) -> bool {
        if self
            .fields_written_outside_init
            .contains(&(owner.to_string(), name.to_string()))
        {
            return true;
        }
        if let Some((decl_owner, _)) = self.resolve_field_flags(owner, name) {
            return self
                .fields_written_outside_init
                .contains(&(decl_owner, name.to_string()));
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
    Field(String, String),
    Param(String, u16),
    Opaque(u32),
}

impl LockId {
    fn display_label(&self) -> String {
        match self {
            LockId::This(c) => format!("this({})", c.replace('/', ".")),
            LockId::ClassLock(c) => format!("{}.class", c.replace('/', ".")),
            LockId::Field(o, n) => format!("{}.{}", o.replace('/', "."), n),
            LockId::Param(ty, slot) => format!("param#{}({})", slot, ty.replace('/', ".")),
            LockId::Opaque(bci) => format!("monitor@{bci}"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ValOrigin {
    This(String),
    Param(String, u16),
    Field(String, String),
    ClassObj(String),
    CollectionCheck(String, String, String),
    ArithOfField(String, String),
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AbsVal {
    producers: BTreeSet<u32>,
    origin: ValOrigin,
    is_cat2: bool,
}

impl AbsVal {
    fn new(bci: u32, origin: ValOrigin, is_cat2: bool) -> Self {
        let mut producers = BTreeSet::new();
        producers.insert(bci);
        Self {
            producers,
            origin,
            is_cat2,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct BlockState {
    stack: Vec<AbsVal>,
    locals: BTreeMap<u16, AbsVal>,
    held_locks: Vec<LockId>,
    may_held_locks: Vec<LockId>,
}

const MAX_MAY_HELD_LOCKS: usize = 16;

fn push_may_lock(may_held: &mut Vec<LockId>, lock: &LockId) {
    if !may_held.contains(lock) && may_held.len() < MAX_MAY_HELD_LOCKS {
        may_held.push(lock.clone());
    }
}

fn is_non_blocking_try_lock(owner: &str, name: &str, desc: &str) -> bool {
    (name == "tryLock" && desc == "()Z")
        || (owner == "java/util/concurrent/locks/StampedLock"
            && matches!(name, "tryReadLock" | "tryWriteLock")
            && desc == "()J")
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

        // May-lock merge: union across incoming paths (capped) so LAOG sees locks held on any path.
        for lock in &other.may_held_locks {
            if !self.may_held_locks.contains(lock) && self.may_held_locks.len() < MAX_MAY_HELD_LOCKS
            {
                self.may_held_locks.push(lock.clone());
                changed = true;
            }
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
        ValOrigin::Field(o, n) => LockId::Field(o.clone(), n.clone()),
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
}

#[derive(Clone, Debug)]
struct LockAcquireEvent {
    bci: u32,
    line: Option<u16>,
    lock: LockId,
    held_before: Vec<LockId>,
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
    /// Operand producer BCIs consumed by each instruction index.
    consumed_producers: Vec<BTreeSet<u32>>,
    /// Top/stored value origin consumed by conditional branch, PUTFIELD/PUTSTATIC, or call.
    operand_origins: Vec<Vec<ValOrigin>>,
    /// Lock acquisitions recorded with their held-locks context.
    lock_acquires: Vec<LockAcquireEvent>,
    /// Call sites recorded with receiver origin and held-locks context.
    calls: Vec<CallEvent>,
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

    let mut min_lock_depth = vec![usize::MAX; insns.len()];
    let mut consumed_producers = vec![BTreeSet::new(); insns.len()];
    let mut operand_origins = vec![Vec::new(); insns.len()];
    let mut lock_acquires = Vec::new();
    let mut calls = Vec::new();
    let mut recorded_acquires: HashSet<(u32, LockId, Vec<LockId>)> = HashSet::new();

    if !blocks.is_empty() {
        let mut block_in: Vec<Option<BlockState>> = vec![None; blocks.len()];
        block_in[0] = Some(BlockState {
            stack: Vec::new(),
            locals: init_locals,
            held_locks: init_locks.clone(),
            may_held_locks: init_locks,
        });

        let mut visits = vec![0usize; blocks.len()];
        let mut worklist = VecDeque::new();
        worklist.push_back(0usize);

        while let Some(b_id) = worklist.pop_front() {
            let Some(mut st) = block_in[b_id].clone() else {
                continue;
            };
            let blk = &blocks[b_id];
            let lock_depth_decreased = st.held_locks.len() < min_lock_depth[blk.start_idx];
            if (visits[b_id] >= 32 && !lock_depth_decreased) || visits[b_id] >= 64 {
                continue;
            }
            visits[b_id] += 1;

            for idx in blk.start_idx..=blk.end_idx {
                let insn = &insns[idx];
                let op = insn.opcode;
                let bci = insn.bci;
                min_lock_depth[idx] = min_lock_depth[idx].min(st.held_locks.len());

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
                        st.stack.push(AbsVal::new(bci, ValOrigin::Other, is_cat2));
                    }
                    OP_LDC | OP_LDC_W => {
                        let origin = match insn.operand {
                            Operand::CpIndex(cp_idx) => cv
                                .cp
                                .class_name(cp_idx)
                                .ok()
                                .map(|c| ValOrigin::ClassObj(c.into_owned()))
                                .unwrap_or(ValOrigin::Other),
                            _ => ValOrigin::Other,
                        };
                        st.stack.push(AbsVal::new(bci, origin, false));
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
                        let mut arith_field: Option<(String, String)> = None;
                        let mut prods = BTreeSet::new();
                        prods.insert(bci);
                        for _ in 0..pops {
                            if let Some(v) = st.stack.pop() {
                                consumed_producers[idx].extend(&v.producers);
                                prods.extend(v.producers);
                                match v.origin {
                                    ValOrigin::Field(o, n) | ValOrigin::ArithOfField(o, n) => {
                                        arith_field = Some((o, n));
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
                            Some((o, n)) => ValOrigin::ArithOfField(o, n),
                            None => ValOrigin::Other,
                        };
                        st.stack.push(AbsVal {
                            producers: prods,
                            origin,
                            is_cat2,
                        });
                    }
                    OP_IINC => {
                        if let Operand::Iinc { index, .. } = insn.operand {
                            if let Some(val) = st.locals.get_mut(&index) {
                                consumed_producers[idx].extend(&val.producers);
                                val.producers.insert(bci);
                                if let ValOrigin::Field(o, n) = &val.origin {
                                    val.origin = ValOrigin::ArithOfField(o.clone(), n.clone());
                                }
                            }
                        }
                    }
                    OP_I2L..=OP_I2S => {
                        if let Some(mut v) = st.stack.pop() {
                            consumed_producers[idx].extend(&v.producers);
                            v.producers.insert(bci);
                            v.is_cat2 =
                                matches!(op, OP_I2L | OP_I2D | OP_F2L | OP_F2D | OP_D2L | OP_L2D);
                            st.stack.push(v);
                        }
                    }
                    OP_LCMP..=OP_DCMPG => {
                        let mut prods = BTreeSet::new();
                        prods.insert(bci);
                        for _ in 0..2 {
                            if let Some(v) = st.stack.pop() {
                                consumed_producers[idx].extend(&v.producers);
                                prods.extend(v.producers);
                            }
                        }
                        st.stack.push(AbsVal {
                            producers: prods,
                            origin: ValOrigin::Other,
                            is_cat2: false,
                        });
                    }
                    op if (OP_IFEQ..=OP_IFLE).contains(&op)
                        || op == OP_IFNULL
                        || op == OP_IFNONNULL =>
                    {
                        if let Some(v) = st.stack.pop() {
                            consumed_producers[idx].extend(v.producers);
                            operand_origins[idx].push(v.origin);
                        }
                    }
                    op if (OP_IF_ICMPEQ..=OP_IF_ACMPNE).contains(&op) => {
                        for _ in 0..2 {
                            if let Some(v) = st.stack.pop() {
                                consumed_producers[idx].extend(v.producers);
                                operand_origins[idx].push(v.origin);
                            }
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
                                ValOrigin::Field(owner, name),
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
                            consumed_producers[idx].extend(obj.producers);
                            operand_origins[idx].push(obj.origin);
                        }
                        if let Some((owner, name, desc)) = field_ref_target(cv, insn) {
                            st.stack.push(AbsVal::new(
                                bci,
                                ValOrigin::Field(owner, name),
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
                            consumed_producers[idx].extend(o.producers);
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
                            popped.first().map(|v| v.origin.clone())
                        } else {
                            None
                        };
                        if let Some(ro) = &recv_origin {
                            operand_origins[idx].push(ro.clone());
                        }

                        if let Some((owner, name, desc)) = &target {
                            calls.push(CallEvent {
                                bci,
                                line: code.line_for_bci(bci),
                                owner: owner.clone(),
                                name: name.clone(),
                                descriptor: desc.clone(),
                                opcode: op,
                                receiver_origin: recv_origin.clone(),
                                held_locks: st.may_held_locks.clone(),
                            });

                            if prog.is_lock_acquire(owner, name) {
                                let lock = recv_origin
                                    .as_ref()
                                    .map(|o| origin_to_lock(o, bci))
                                    .unwrap_or(LockId::Opaque(bci));
                                if !is_non_blocking_try_lock(owner, name, desc)
                                    && recorded_acquires.insert((
                                        bci,
                                        lock.clone(),
                                        st.may_held_locks.clone(),
                                    ))
                                {
                                    lock_acquires.push(LockAcquireEvent {
                                        bci,
                                        line: code.line_for_bci(bci),
                                        lock: lock.clone(),
                                        held_before: st.may_held_locks.clone(),
                                    });
                                }
                                st.held_locks.push(lock.clone());
                                push_may_lock(&mut st.may_held_locks, &lock);
                            } else if prog.is_lock_release(owner, name) {
                                let lock = recv_origin
                                    .as_ref()
                                    .map(|o| origin_to_lock(o, bci))
                                    .unwrap_or(LockId::Opaque(bci));
                                if let Some(pos) = st.held_locks.iter().rposition(|l| l == &lock) {
                                    st.held_locks.remove(pos);
                                } else {
                                    let _ = st.held_locks.pop();
                                }
                                if let Some(pos) =
                                    st.may_held_locks.iter().rposition(|l| l == &lock)
                                {
                                    st.may_held_locks.remove(pos);
                                }
                            }
                        }

                        if let Some(desc_str) = callsite_desc.as_deref() {
                            let ret_ty = desc_str.rsplit(')').next().unwrap_or("V");
                            if ret_ty != "V" {
                                let ret_origin = if let (
                                    Some((owner, name, _)),
                                    Some(ValOrigin::Field(fo, fnm)),
                                ) = (&target, recv_origin)
                                {
                                    if is_collection_cta_read(owner, name) {
                                        ValOrigin::CollectionCheck(fo, fnm, name.clone())
                                    } else {
                                        ValOrigin::Other
                                    }
                                } else {
                                    ValOrigin::Other
                                };
                                st.stack
                                    .push(AbsVal::new(bci, ret_origin, is_cat2_desc(ret_ty)));
                            }
                        }
                    }
                    OP_NEW => {
                        st.stack.push(AbsVal::new(bci, ValOrigin::Other, false));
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
                        if let Some(v) = st.stack.pop() {
                            consumed_producers[idx].extend(v.producers);
                        }
                        st.stack.push(AbsVal::new(bci, ValOrigin::Other, false));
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
                        if recorded_acquires.insert((
                            bci,
                            lock.clone(),
                            st.may_held_locks.clone(),
                        )) {
                            lock_acquires.push(LockAcquireEvent {
                                bci,
                                line: code.line_for_bci(bci),
                                lock: lock.clone(),
                                held_before: st.may_held_locks.clone(),
                            });
                        }
                        st.held_locks.push(lock.clone());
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
                        if let Some(pos) = st.held_locks.iter().rposition(|l| l == &lock) {
                            st.held_locks.remove(pos);
                        } else {
                            let _ = st.held_locks.pop();
                        }
                        if let Some(pos) = st.may_held_locks.iter().rposition(|l| l == &lock) {
                            st.may_held_locks.remove(pos);
                        }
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

            for &succ in &blk.succs {
                let changed = match block_in[succ].as_mut() {
                    None => {
                        block_in[succ] = Some(st.clone());
                        true
                    }
                    Some(existing) => existing.merge_from(&st),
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
                    may_held_locks: st.may_held_locks.clone(),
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

    Ok(AnalyzedMethod {
        cv,
        method,
        code,
        insns,
        bci_to_idx,
        blocks,
        insn_to_block,
        min_lock_depth,
        consumed_producers,
        operand_origins,
        lock_acquires,
        calls,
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
    if start_idx == target_idx {
        return true;
    }
    let start_blk = am.insn_to_block[start_idx];
    let target_blk = am.insn_to_block[target_idx];

    // Check remaining instructions in start_blk after start_idx.
    for idx in (start_idx + 1)..=am.blocks[start_blk].end_idx {
        if stop_idx == Some(idx) {
            return false;
        }
        if require_unlocked && am.min_lock_depth[idx] > 0 {
            return false;
        }
        if require_locked && am.min_lock_depth[idx] == 0 {
            return false;
        }
        if idx == target_idx {
            return true;
        }
    }

    let mut visited = vec![false; am.blocks.len()];
    let mut queue = VecDeque::new();
    for &s_blk in &am.blocks[start_blk].succs {
        if !visited[s_blk] {
            visited[s_blk] = true;
            queue.push_back(s_blk);
        }
    }

    while let Some(b_id) = queue.pop_front() {
        let blk = &am.blocks[b_id];
        let mut blocked = false;
        for idx in blk.start_idx..=blk.end_idx {
            if stop_idx == Some(idx) {
                blocked = true;
                break;
            }
            if require_unlocked && am.min_lock_depth[idx] > 0 {
                blocked = true;
                break;
            }
            if require_locked && am.min_lock_depth[idx] == 0 {
                blocked = true;
                break;
            }
            if b_id == target_blk && idx == target_idx {
                return true;
            }
        }
        if !blocked {
            for &s_blk in &blk.succs {
                if !visited[s_blk] {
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
    let scan = |range: std::ops::RangeInclusive<usize>| -> Option<bool> {
        for idx in range {
            if idx == avoid_idx {
                return Some(false);
            }
            if is_return_or_throw(am.insns[idx].opcode) {
                return Some(true);
            }
        }
        None
    };
    let start_blk = am.insn_to_block[from_idx];
    if let Some(found) = scan((from_idx + 1)..=am.blocks[start_blk].end_idx) {
        return found;
    }
    let mut visited = vec![false; am.blocks.len()];
    let mut queue: VecDeque<usize> = VecDeque::new();
    for &b in &am.blocks[start_blk].succs {
        if !visited[b] {
            visited[b] = true;
            queue.push_back(b);
        }
    }
    while let Some(b) = queue.pop_front() {
        let blk = &am.blocks[b];
        match scan(blk.start_idx..=blk.end_idx) {
            Some(true) => return true,
            Some(false) => continue,
            None => {
                for &s_blk in &blk.succs {
                    if !visited[s_blk] {
                        visited[s_blk] = true;
                        queue.push_back(s_blk);
                    }
                }
            }
        }
    }
    false
}

/// True when the value consumed at `idx` is (transitively, through operand producers and
/// locals) computed from the value produced at `src_bci`.
fn value_depends_on(am: &AnalyzedMethod<'_>, idx: usize, src_bci: u32) -> bool {
    let mut stack: Vec<u32> = am.consumed_producers[idx].iter().copied().collect();
    let mut seen = HashSet::new();
    while let Some(bci) = stack.pop() {
        if bci == src_bci {
            return true;
        }
        if !seen.insert(bci) || seen.len() > 512 {
            continue;
        }
        if let Some(&p_idx) = am.bci_to_idx.get(&bci) {
            if p_idx != idx {
                stack.extend(am.consumed_producers[p_idx].iter().copied());
            }
        }
    }
    false
}

/// True when every path from method entry to `r_idx` passes an atomic CAS (or `tryLock`) whose
/// result feeds a branch: only the thread that won the CAS reaches the window.
fn cas_guard_dominates(am: &AnalyzedMethod<'_>, prog: &ProgramIndex<'_>, r_idx: usize) -> bool {
    for (i, insn) in am.insns.iter().enumerate().take(r_idx) {
        if !is_invoke(insn.opcode) {
            continue;
        }
        let Some((owner, name, _)) = invoke_target(am.cv, insn) else {
            continue;
        };
        if !(is_cas_call(&owner, &name) || (name == "tryLock" && prog.is_lock_type(&owner))) {
            continue;
        }
        let feeds_branch = am.insns.iter().enumerate().any(|(c, ci)| {
            is_cond_branch(ci.opcode) && am.consumed_producers[c].contains(&insn.bci)
        });
        if feeds_branch && !cfg_reachable_between(am, 0, r_idx, false, false, Some(i)) {
            return true;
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
        let mut written_fields_in_loop: HashSet<(String, String)> = HashSet::new();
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
                if let Some((owner, name, _)) = field_ref_target(am.cv, l_insn) {
                    if matches!(l_insn.opcode, OP_PUTFIELD | OP_PUTSTATIC) {
                        written_fields_in_loop.insert((owner.clone(), name.clone()));
                    }
                    if let Some((_, flags)) = prog.resolve_field_flags(&owner, &name) {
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
                        || is_fence_or_atomic_call(&owner, &cname)
                    {
                        has_barrier = true;
                        break;
                    }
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
                if written_fields_in_loop.contains(&(owner.clone(), fname.clone())) {
                    continue;
                }
                let resolved = prog.resolve_field_flags(&owner, &fname);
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
                } else if !prog.is_field_written_outside_init(&owner, &fname) {
                    continue;
                }

                if reported_fields.insert((owner.clone(), fname.clone())) {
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

fn detect_broken_dcl(
    am: &AnalyzedMethod<'_>,
    prog: &ProgramIndex<'_>,
    dcl_reported: &mut HashSet<(String, String, String, String, String)>,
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
        if !fdesc.starts_with('L') && !fdesc.starts_with('[') {
            continue;
        }
        let Some((_, flags)) = prog.resolve_field_flags(&owner, &fname) else {
            continue;
        };
        if (flags & ACC_VOLATILE) != 0 || (flags & ACC_FINAL) != 0 {
            continue;
        }

        // Find IFNULL / IFNONNULL consuming r1_bci.
        let Some((c1_idx, c1_insn)) = am.insns.iter().enumerate().find(|&(idx, insn)| {
            idx > r1_idx
                && (insn.opcode == OP_IFNULL || insn.opcode == OP_IFNONNULL)
                && am.min_lock_depth[idx] == 0
                && am.consumed_producers[idx].contains(&r1_insn.bci)
        }) else {
            continue;
        };

        // Find lock acquisition reachable from c1_idx.
        let Some(acq) = am.lock_acquires.iter().find(|acq| {
            am.bci_to_idx
                .get(&acq.bci)
                .map(|&l_idx| cfg_reachable_between(am, c1_idx, l_idx, false, false, None))
                .unwrap_or(false)
        }) else {
            continue;
        };
        let l_idx = am.bci_to_idx[&acq.bci];

        // Inside locked region: second read of same field followed by write to same field.
        let r2_match = am.insns.iter().enumerate().find(|&(idx, insn)| {
            idx > l_idx
                && am.min_lock_depth[idx] > 0
                && (insn.opcode == OP_GETFIELD || insn.opcode == OP_GETSTATIC)
                && field_ref_target(am.cv, insn)
                    .map(|(o, n, _)| o == owner && n == fname)
                    .unwrap_or(false)
                && cfg_reachable_between(am, l_idx, idx, false, false, None)
        });
        let Some((r2_idx, r2_insn)) = r2_match else {
            continue;
        };

        let w_match = am.insns.iter().enumerate().find(|&(idx, insn)| {
            idx > r2_idx
                && am.min_lock_depth[idx] > 0
                && (insn.opcode == OP_PUTFIELD || insn.opcode == OP_PUTSTATIC)
                && field_ref_target(am.cv, insn)
                    .map(|(o, n, _)| o == owner && n == fname)
                    .unwrap_or(false)
                && cfg_reachable_between(am, r2_idx, idx, false, true, None)
        });
        let Some((_, w_insn)) = w_match else {
            continue;
        };

        let key = (
            cls.clone(),
            mname.clone(),
            mdesc.clone(),
            owner.clone(),
            fname.clone(),
        );
        if dcl_reported.insert(key) {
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

fn detect_non_atomic_volatile_rmw(
    am: &AnalyzedMethod<'_>,
    prog: &ProgramIndex<'_>,
    rmw_reported: &mut HashSet<(String, String, String, String, String)>,
    out: &mut Vec<ConcurrencyFinding>,
) {
    let mname = s(&am.method.name);
    if mname == "<init>" || mname == "<clinit>" || (am.method.access_flags & ACC_SYNCHRONIZED) != 0 {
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
        if am.min_lock_depth[w_idx] > 0 {
            continue;
        }
        let Some((owner, fname, fdesc)) = field_ref_target(am.cv, w_insn) else {
            continue;
        };
        let Some((_, flags)) = prog.resolve_field_flags(&owner, &fname) else {
            continue;
        };
        if (flags & ACC_VOLATILE) == 0 {
            continue;
        }

        // First operand pushed to PUTFIELD/PUTSTATIC value is operand_origins[w_idx][0].
        let is_arith_of_same_field = am.operand_origins[w_idx]
            .first()
            .map(|orig| matches!(orig, ValOrigin::ArithOfField(o, n) if o == &owner && n == &fname))
            .unwrap_or(false);

        if !is_arith_of_same_field {
            // Also check consumed_producers for an arith/IINC op and same-field GETFIELD/GETSTATIC.
            let has_arith_prod = am.consumed_producers[w_idx].iter().any(|&p_bci| {
                am.bci_to_idx
                    .get(&p_bci)
                    .map(|&p_idx| {
                        let op = am.insns[p_idx].opcode;
                        is_arith_or_bit_op(op) || op == OP_IINC
                    })
                    .unwrap_or(false)
            });
            let has_same_read = am.consumed_producers[w_idx].iter().any(|&p_bci| {
                am.bci_to_idx
                    .get(&p_bci)
                    .map(|&p_idx| {
                        let insn = &am.insns[p_idx];
                        (insn.opcode == OP_GETFIELD || insn.opcode == OP_GETSTATIC)
                            && field_ref_target(am.cv, insn)
                                .map(|(o, n, _)| o == owner && n == fname)
                                .unwrap_or(false)
                    })
                    .unwrap_or(false)
            });
            if !(has_arith_prod && has_same_read) {
                continue;
            }
        }

        let key = (
            cls.clone(),
            mname.to_string(),
            mdesc.clone(),
            owner.clone(),
            fname.clone(),
        );
        if rmw_reported.insert(key) {
            let read_bci = am.consumed_producers[w_idx]
                .iter()
                .copied()
                .find(|&p_bci| {
                    am.bci_to_idx
                        .get(&p_bci)
                        .map(|&p_idx| {
                            let insn = &am.insns[p_idx];
                            (insn.opcode == OP_GETFIELD || insn.opcode == OP_GETSTATIC)
                                && field_ref_target(am.cv, insn)
                                    .map(|(o, n, _)| o == owner && n == fname)
                                    .unwrap_or(false)
                        })
                        .unwrap_or(false)
                })
                .unwrap_or(w_insn.bci);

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
}

// ---------------------------------------------------------------------------
// Detector 3: Unsynchronized Check-Then-Act
// ---------------------------------------------------------------------------

/// Program-wide facts the check-then-act detector needs as evidence of concurrent use.
struct CtaEvidence {
    /// `(accessing class, declaring class, field)` read or written somewhere in the accessing
    /// class while a lock is held (outside constructors / static initializers).
    locked_field_access: HashSet<(String, String, String)>,
}

impl CtaEvidence {
    fn collect(methods: &[AnalyzedMethod<'_>], prog: &ProgramIndex<'_>) -> Self {
        let mut locked_field_access = HashSet::new();
        for am in methods {
            let mname = s(&am.method.name);
            if mname == "<init>" || mname == "<clinit>" {
                continue;
            }
            let cls = s(&am.cv.this_class);
            for (idx, insn) in am.insns.iter().enumerate() {
                if am.min_lock_depth[idx] == 0
                    || !matches!(insn.opcode, OP_GETFIELD | OP_PUTFIELD | OP_GETSTATIC | OP_PUTSTATIC)
                {
                    continue;
                }
                if let Some((owner, name, _)) = field_ref_target(am.cv, insn) {
                    let decl = prog
                        .resolve_field_flags(&owner, &name)
                        .map(|(d, _)| d)
                        .unwrap_or(owner);
                    locked_field_access.insert((cls.to_string(), decl, name));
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
    dcl_reported: &HashSet<(String, String, String, String, String)>,
    rmw_reported: &HashSet<(String, String, String, String, String)>,
    out: &mut Vec<ConcurrencyFinding>,
) {
    let mname = s(&am.method.name);
    if mname == "<init>" || mname == "<clinit>" || (am.method.access_flags & ACC_SYNCHRONIZED) != 0 {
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
    let mut field_writes: HashMap<(String, String), Vec<usize>> = HashMap::new();
    let mut coll_writes: HashMap<(String, String), Vec<(usize, String)>> = HashMap::new();
    for (idx, insn) in am.insns.iter().enumerate() {
        if am.min_lock_depth[idx] > 0 {
            continue;
        }
        let op = insn.opcode;
        if is_cond_branch(op) {
            branches.push(idx);
        } else if op == OP_PUTFIELD || op == OP_PUTSTATIC {
            if let Some((o, n, _)) = field_ref_target(am.cv, insn) {
                field_writes.entry((o, n)).or_default().push(idx);
            }
        } else if is_invoke(op) {
            let Some((o, m, _)) = invoke_target(am.cv, insn) else {
                continue;
            };
            let is_write = is_collection_cta_write(&o, &m)
                || (m == "replace" && is_collection_cta_write(&o, "put"));
            if !is_write {
                continue;
            }
            if let Some(ValOrigin::Field(fo, fnm)) = am.operand_origins[idx].first() {
                coll_writes
                    .entry((fo.clone(), fnm.clone()))
                    .or_default()
                    .push((idx, m));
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
        if am.min_lock_depth[r_idx] > 0 {
            continue;
        }
        let Some((owner, fname, fdesc)) = field_ref_target(am.cv, r_insn) else {
            continue;
        };
        let fkey = (owner.clone(), fname.clone());
        let Some(writes) = field_writes.get(&fkey) else {
            continue;
        };
        if reported_fields.contains(&fkey) {
            continue;
        }
        let Some((decl, flags)) = prog.resolve_field_flags(&owner, &fname) else {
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
        );
        if dcl_reported.contains(&key) || rmw_reported.contains(&key) {
            continue;
        }
        let lock_evidence = ev
            .locked_field_access
            .contains(&(cls.clone(), decl.clone(), fname.clone()))
            || prog.guarded_by_fields.contains(&(decl.clone(), fname.clone()));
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
            if c_idx <= r_idx || !am.consumed_producers[c_idx].contains(&r_insn.bci) {
                continue;
            }
            for &w_idx in writes {
                if w_idx <= c_idx {
                    continue;
                }
                if cfg_reachable_between(am, c_idx, w_idx, true, false, Some(r_idx))
                    && (can_exit_avoiding(am, c_idx, w_idx)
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
        if !is_invoke(r_insn.opcode) || am.min_lock_depth[r_idx] > 0 {
            continue;
        }
        let Some((c_owner, c_method, _)) = invoke_target(am.cv, r_insn) else {
            continue;
        };
        if !is_collection_cta_read(&c_owner, &c_method) {
            continue;
        }
        let Some(ValOrigin::Field(f_owner, f_name)) = am.operand_origins[r_idx].first().cloned()
        else {
            continue;
        };
        let fkey = (f_owner.clone(), f_name.clone());
        let Some(writes) = coll_writes.get(&fkey) else {
            continue;
        };
        if reported_cols.contains(&fkey) || !prog.is_concurrent_collection_field(&f_owner, &f_name)
        {
            continue;
        }

        // (b1) a branch on the check result controls the mutation.
        let mut hit: Option<(Option<usize>, usize, &str)> = None;
        'search: for &c_idx in &branches {
            if c_idx <= r_idx || !am.consumed_producers[c_idx].contains(&r_insn.bci) {
                continue;
            }
            for (w_idx, w_method) in writes {
                if *w_idx <= c_idx {
                    continue;
                }
                if cfg_reachable_between(am, c_idx, *w_idx, true, false, Some(r_idx))
                    && can_exit_avoiding(am, c_idx, *w_idx)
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
                .find(|(w_idx, w_method)| {
                    *w_idx > r_idx
                        && matches!(w_method.as_str(), "put" | "replace")
                        && value_depends_on(am, *w_idx, r_insn.bci)
                        && cfg_reachable_between(am, r_idx, *w_idx, true, false, None)
                })
                .map(|(w_idx, w_method)| (None, *w_idx, w_method.as_str()));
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

fn method_has_lock_order_tiebreaker(am: &AnalyzedMethod<'_>) -> bool {
    let has_hash_or_compare_call = am.calls.iter().any(|c| {
        (c.owner == "java/lang/System" && c.name == "identityHashCode")
            || (c.owner == "java/util/Objects" && c.name == "hashCode")
            || (c.owner == "java/lang/Integer" && c.name == "compare")
            || (c.owner == "java/lang/Long" && c.name == "compare")
    });
    if has_hash_or_compare_call {
        return true;
    }

    // Check if an integer/long field or id getter feeds into an ordering branch before lock acquire.
    let first_acq_idx = am
        .lock_acquires
        .iter()
        .filter_map(|a| am.bci_to_idx.get(&a.bci).copied())
        .min()
        .unwrap_or(am.insns.len());

    for (idx, insn) in am.insns.iter().enumerate() {
        if idx >= first_acq_idx {
            break;
        }
        if is_cond_branch(insn.opcode) || insn.opcode == OP_LCMP {
            let reads_id_field = am.consumed_producers[idx].iter().any(|&p_bci| {
                am.bci_to_idx
                    .get(&p_bci)
                    .map(|&p_idx| {
                        let pi = &am.insns[p_idx];
                        (pi.opcode == OP_GETFIELD || pi.opcode == OP_GETSTATIC)
                            && field_ref_target(am.cv, pi)
                                .map(|(_, _, d)| d == "I" || d == "J")
                                .unwrap_or(false)
                    })
                    .unwrap_or(false)
            });
            if reads_id_field {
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
                    ValOrigin::Field(o, n) => Some(LockId::Field(o.clone(), n.clone())),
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
        LockId::Field(o, n) => Some(LockId::Field(o.clone(), n.clone())),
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

/// Resolve a call site to the indices of analyzed methods it may execute.
fn resolve_call_targets(
    prog: &ProgramIndex<'_>,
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
    if opcode == OP_INVOKESTATIC || opcode == OP_INVOKESPECIAL || name == "<init>" {
        return out;
    }
    // Virtual / interface dispatch: overriding implementations in program subtypes.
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
            if let Some(&idx) = method_index.get(&(sub.as_str(), name, desc)) {
                if !out.contains(&idx) && !overrides.contains(&idx) {
                    overrides.push(idx);
                }
                if out.len() + overrides.len() > LAOG_MAX_CHA_FANOUT {
                    return out;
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
            LockId::Field(owner, name) => match self.prog.resolve_field_flags(owner, name) {
                Some((decl, _)) if &decl != owner => LockId::Field(decl, name.clone()),
                _ => lock.clone(),
            },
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
                    resolve_call_targets(prog, &method_index, key.0, key.1, key.2, key.3)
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
        let has_tiebreaker = method_has_lock_order_tiebreaker(am);

        // Intra-method nested locks.
        for acq in &am.lock_acquires {
            if acq.held_before.is_empty() {
                continue;
            }
            let inner_id = interner.intern(&acq.lock);
            let held_ids: Vec<u32> = acq.held_before.iter().map(|l| interner.intern(l)).collect();
            // Re-entrant acquisition of a monitor already held orders nothing.
            if held_ids.contains(&inner_id) {
                continue;
            }
            for (outer, &outer_id) in acq.held_before.iter().zip(&held_ids) {
                if let Some(self_ty) = is_symmetric_self_type(outer, &acq.lock) {
                    if !has_tiebreaker && reported_symmetric.insert((i, self_ty.clone())) {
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
            let outer_ids: Vec<u32> = call.held_locks.iter().map(|l| interner.intern(l)).collect();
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
                    // `shutdown()`, which takes `writer` again) adds no ordering.
                    if outer_ids.contains(&inner_id) {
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
                            if !has_tiebreaker && reported_symmetric.insert((i, self_ty.clone())) {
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
    // sites[callee] = (caller, call site already holds a lock)
    let mut sites: Vec<Vec<(usize, bool)>> = vec![Vec::new(); n];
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
                let locked = am
                    .bci_to_idx
                    .get(&call.bci)
                    .is_some_and(|&idx| am.min_lock_depth[idx] > 0);
                sites[callee].push((caller, locked));
            }
        }
    }
    let mut entry_locked: Vec<bool> = (0..n)
        .map(|i| !escaped_or_unlocked[i] && !sites[i].is_empty())
        .collect();
    loop {
        let mut changed = false;
        for m in 0..n {
            if entry_locked[m]
                && sites[m]
                    .iter()
                    .any(|&(caller, locked)| !locked && !entry_locked[caller])
            {
                entry_locked[m] = false;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for (am, locked) in methods.iter_mut().zip(entry_locked) {
        if locked {
            for d in &mut am.min_lock_depth {
                *d += 1;
            }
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
    const OP_ALOAD_1: u8 = 0x2B;
    const OP_ALOAD_2: u8 = 0x2C;
    const OP_IFNE: u8 = 0x9A;

    struct MiniClassBuilder {
        this_class: String,
        super_class: String,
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
                cp: Vec::new(),
                fields: Vec::new(),
                methods: Vec::new(),
                bootstrap_methods: Vec::new(),
            }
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

            if let Some(bsm_attr_name) = bsm_attr_name {
                out.extend_from_slice(&1u16.to_be_bytes());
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
            } else {
                out.extend_from_slice(&0u16.to_be_bytes());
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

        // Negative 1: Account.transfer with System.identityHashCode tiebreaker -> 0 findings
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
        safe_code.push(OP_IF_ICMPEQ);
        safe_code.extend_from_slice(&11i16.to_be_bytes());
        safe_code.extend_from_slice(&[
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
            LockId::Field("com/example/IndyTest".into(), "lockA".into())
        );
        assert_eq!(
            am.lock_acquires[1].lock,
            LockId::Field("com/example/IndyTest".into(), "lockB".into())
        );
        assert_eq!(
            am.lock_acquires[1].held_before,
            vec![LockId::Field("com/example/IndyTest".into(), "lockA".into())]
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
        let expected = LockId::Field("com/example/Dup2Test".into(), "lockA".into());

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
}
