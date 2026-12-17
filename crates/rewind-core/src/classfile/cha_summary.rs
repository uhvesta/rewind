use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use super::parser::{
    descriptor_param_count, descriptor_return_type, parse_class, parse_descriptor_param_types,
    ClassView, Instruction, MethodView, Operand, ACC_ABSTRACT, ACC_FINAL, ACC_INTERFACE,
    ACC_NATIVE, ACC_PRIVATE, ACC_STATIC, ACC_SYNCHRONIZED, ACC_VOLATILE,
};
use super::zip_scan::{scan_classpath, ClasspathScanResult};

/// Magic header for `.rewind/class-summary-v1.bin`.
pub const SUMMARY_MAGIC: &[u8; 8] = b"RWCSUM01";
/// Binary format version for `.rewind/class-summary-v1.bin`.
pub const SUMMARY_VERSION: u32 = 9;

pub const FLAG_READS_SHARED: u16 = 0x0001;
pub const FLAG_WRITES_SHARED: u16 = 0x0002;
pub const FLAG_HAS_SYNC: u16 = 0x0004;
pub const FLAG_HAS_ENV_OR_CLOCK: u16 = 0x0008;
pub const FLAG_HAS_YIELD_FREE_LOOP: u16 = 0x0010;
pub const FLAG_RETURNS_FRESH: u16 = 0x0020;
pub const FLAG_ARG_ESCAPE_MASK: u16 = 0x3FC0;
pub const FLAG_IS_EFFECTIVELY_FINAL_CLASS: u16 = 0x4000;
pub const FLAG_RESERVED: u16 = 0x8000;
/// Internal analysis-only flag indicating the method must synchronize along all normal
/// returning paths and across all resolved dispatch targets (shares bit 15 with
/// `FLAG_RESERVED`; stripped before `MethodSummaryEntry` creation and binary serialization).
pub(crate) const FLAG_MUST_SYNC: u16 = FLAG_RESERVED;

pub const EF_STATIC_CLINIT_ONLY: u8 = 0x01;
pub const EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED: u8 = 0x02;

/// Bitmask of all method side-effect / non-determinism summary flags.
pub const EFFECT_FLAGS_MASK: u16 = FLAG_READS_SHARED
    | FLAG_WRITES_SHARED
    | FLAG_HAS_SYNC
    | FLAG_HAS_ENV_OR_CLOCK
    | FLAG_HAS_YIELD_FREE_LOOP;

/// Returns `true` when `flags` carries no shared-memory, sync, env/clock, or yield-free-loop effects.
pub fn is_pure_method_flags(flags: u16) -> bool {
    (flags & EFFECT_FLAGS_MASK) == 0
}

const PROPAGATED_METHOD_FLAGS: u16 = EFFECT_FLAGS_MASK;
const PROPAGATED_BASE_FLAGS: u16 =
    FLAG_READS_SHARED | FLAG_WRITES_SHARED | FLAG_HAS_SYNC | FLAG_HAS_ENV_OR_CLOCK;
const CHA_FANOUT_CAP: usize = 64;
const MAX_ALLOC_SITE_BITS: usize = 64;

// JVM opcode constants used by summary passes.
const OP_NOP: u8 = 0x00;
const OP_ACONST_NULL: u8 = 0x01;
const OP_ICONST_M1: u8 = 0x02;
#[cfg(test)]
const OP_ICONST_0: u8 = 0x03;
#[cfg(test)]
const OP_ICONST_1: u8 = 0x04;
const OP_ICONST_5: u8 = 0x08;
const OP_LCONST_0: u8 = 0x09;
const OP_LCONST_1: u8 = 0x0A;
const OP_FCONST_0: u8 = 0x0B;
const OP_FCONST_2: u8 = 0x0D;
const OP_DCONST_0: u8 = 0x0E;
const OP_DCONST_1: u8 = 0x0F;
const OP_BIPUSH: u8 = 0x10;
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
#[cfg(test)]
const OP_ILOAD_1: u8 = 0x1B;
const OP_ILOAD_3: u8 = 0x1D;
const OP_LLOAD_0: u8 = 0x1E;
const OP_LLOAD_3: u8 = 0x21;
const OP_FLOAD_0: u8 = 0x22;
const OP_FLOAD_3: u8 = 0x25;
const OP_DLOAD_0: u8 = 0x26;
const OP_DLOAD_3: u8 = 0x29;
const OP_ALOAD_0: u8 = 0x2A;
#[cfg(test)]
const OP_ALOAD_1: u8 = 0x2B;
#[cfg(test)]
const OP_ALOAD_2: u8 = 0x2C;
const OP_ALOAD_3: u8 = 0x2D;
const OP_IALOAD: u8 = 0x2E;
const OP_LALOAD: u8 = 0x2F;
const OP_DALOAD: u8 = 0x31;
const OP_AALOAD: u8 = 0x32;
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
const OP_LASTORE: u8 = 0x50;
const OP_DASTORE: u8 = 0x52;
const OP_AASTORE: u8 = 0x53;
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
const OP_IDIV: u8 = 0x6C;
const OP_LDIV: u8 = 0x6D;
const OP_IREM: u8 = 0x70;
const OP_LREM: u8 = 0x71;
const OP_DREM: u8 = 0x73;
const OP_INEG: u8 = 0x74;
const OP_LNEG: u8 = 0x75;
const OP_FNEG: u8 = 0x76;
const OP_DNEG: u8 = 0x77;
const OP_ISHL: u8 = 0x78;
const OP_LSHL: u8 = 0x79;
const OP_ISHR: u8 = 0x7A;
const OP_LSHR: u8 = 0x7B;
const OP_IUSHR: u8 = 0x7C;
const OP_LUSHR: u8 = 0x7D;
const OP_IAND: u8 = 0x7E;
const OP_LXOR: u8 = 0x83;
const OP_IINC: u8 = 0x84;
const OP_I2L: u8 = 0x85;
const OP_I2F: u8 = 0x86;
const OP_I2D: u8 = 0x87;
const OP_L2I: u8 = 0x88;
const OP_L2F: u8 = 0x89;
const OP_L2D: u8 = 0x8A;
const OP_F2I: u8 = 0x8B;
const OP_F2L: u8 = 0x8C;
const OP_F2D: u8 = 0x8D;
const OP_D2I: u8 = 0x8E;
const OP_D2L: u8 = 0x8F;
const OP_D2F: u8 = 0x90;
const OP_I2B: u8 = 0x91;
const OP_I2S: u8 = 0x93;
const OP_LCMP: u8 = 0x94;
const OP_FCMPL: u8 = 0x95;
const OP_FCMPG: u8 = 0x96;
const OP_DCMPL: u8 = 0x97;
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
const OP_LRETURN: u8 = 0xAD;
const OP_FRETURN: u8 = 0xAE;
const OP_DRETURN: u8 = 0xAF;
const OP_ARETURN: u8 = 0xB0;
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

/// Canonical identifier for a JVM method.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MethodId {
    pub class_name: String,
    pub method_name: String,
    pub descriptor: String,
}

/// Canonical identifier for a JVM field.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldId {
    pub owner: String,
    pub name: String,
    pub descriptor: String,
}

/// Summary flags computed for a single method.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MethodSummaryEntry {
    pub class_name: String,
    pub method_name: String,
    pub descriptor: String,
    pub flags: u16,
}

/// Metadata describing an effectively-final field across the classpath.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectivelyFinalField {
    pub owner: String,
    pub name: String,
    pub descriptor: String,
    pub ef_flags: u8,
}

/// Whole-classpath CHA and method/field summary artifact.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClasspathSummary {
    pub version: u32,
    pub classpath_fingerprint: [u8; 32],
    pub methods: Vec<MethodSummaryEntry>,
    pub effectively_final_fields: Vec<EffectivelyFinalField>,
}

/// Whole-classpath class hierarchy built from scanned `.class` files.
#[derive(Clone, Debug, Default)]
pub struct ClassHierarchy {
    pub super_of: BTreeMap<String, Option<String>>,
    pub interfaces_of: BTreeMap<String, Vec<String>>,
    pub direct_subtypes: BTreeMap<String, BTreeSet<String>>,
    pub final_classes: BTreeSet<String>,
    pub effectively_final_classes: BTreeSet<String>,
    pub interface_classes: BTreeSet<String>,
    pub abstract_classes: BTreeSet<String>,
    pub default_method_interfaces: BTreeSet<String>,
}

impl ClassHierarchy {
    /// Returns all transitive strict subtypes of `class_name` in the scanned classpath.
    pub fn all_subtypes(&self, class_name: &str) -> BTreeSet<String> {
        let mut subtypes = BTreeSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(class_name.to_owned());

        while let Some(curr) = queue.pop_front() {
            if let Some(children) = self.direct_subtypes.get(&curr) {
                for child in children {
                    if subtypes.insert(child.clone()) {
                        queue.push_back(child.clone());
                    }
                }
            }
        }
        subtypes
    }

    /// Returns `true` if `sub` equals `sup` or transitively extends/implements `sup`.
    pub fn is_subclass_of(&self, sub: &str, sup: &str) -> bool {
        if sub == sup {
            return true;
        }
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        visited.insert(sub.to_owned());
        queue.push_back(sub.to_owned());

        while let Some(curr) = queue.pop_front() {
            if curr == sup {
                return true;
            }
            if let Some(Some(parent)) = self.super_of.get(&curr) {
                if visited.insert(parent.clone()) {
                    queue.push_back(parent.clone());
                }
            }
            if let Some(ifaces) = self.interfaces_of.get(&curr) {
                for iface in ifaces {
                    if visited.insert(iface.clone()) {
                        queue.push_back(iface.clone());
                    }
                }
            }
        }
        false
    }

    /// Resolves potential concrete dispatch targets for `(owner, name, desc)` via CHA.
    pub fn resolve_virtual_targets(
        &self,
        owner: &str,
        name: &str,
        desc: &str,
        defined_methods: &BTreeSet<MethodId>,
    ) -> Vec<MethodId> {
        self.resolve_virtual_targets_with_external(owner, name, desc, defined_methods)
            .0
    }

    /// Resolves potential concrete dispatch targets for `(owner, name, desc)` via CHA,
    /// returning `(targets, has_external_candidate)` where `has_external_candidate` is `true`
    /// if any candidate receiver type inherits its implementation from an unscanned/external
    /// superclass or superinterface.
    pub fn resolve_virtual_targets_with_external(
        &self,
        owner: &str,
        name: &str,
        desc: &str,
        defined_methods: &BTreeSet<MethodId>,
    ) -> (Vec<MethodId>, bool) {
        let mut targets = BTreeSet::new();
        let mut candidates = Vec::new();
        candidates.push(owner.to_owned());
        candidates.extend(self.all_subtypes(owner));
        let mut has_external_candidate = false;

        for ty in candidates {
            let (resolved_list, inherited_unscanned) =
                self.lookup_method_on_type_with_external(&ty, name, desc, defined_methods);
            for resolved in resolved_list {
                targets.insert(resolved);
            }
            if inherited_unscanned
                && !(ty == owner && is_open_world_owner(owner) && !self.super_of.contains_key(owner))
            {
                has_external_candidate = true;
            }
        }

        (targets.into_iter().collect(), has_external_candidate)
    }

    fn lookup_method_on_type(
        &self,
        start_type: &str,
        name: &str,
        desc: &str,
        defined_methods: &BTreeSet<MethodId>,
    ) -> Vec<MethodId> {
        self.lookup_method_on_type_with_external(start_type, name, desc, defined_methods)
            .0
    }

    fn lookup_method_on_type_with_external(
        &self,
        start_type: &str,
        name: &str,
        desc: &str,
        defined_methods: &BTreeSet<MethodId>,
    ) -> (Vec<MethodId>, bool) {
        let mut visited = BTreeSet::new();
        let mut cur = Some(start_type.to_owned());
        let mut class_chain = Vec::new();
        let mut has_unscanned_super_or_iface = false;
        let start_is_iface = self.interface_classes.contains(start_type);

        while let Some(ty) = cur {
            if !visited.insert(ty.clone()) {
                break;
            }
            let candidate = MethodId {
                class_name: ty.clone(),
                method_name: name.to_owned(),
                descriptor: desc.to_owned(),
            };
            if defined_methods.contains(&candidate) {
                return (vec![candidate], false);
            }
            match self.super_of.get(&ty) {
                Some(sup_opt) => {
                    class_chain.push(ty.clone());
                    cur = sup_opt.clone();
                }
                None => {
                    // `ty` was not scanned on the classpath. Reachable unscanned superclasses
                    // (or `java/lang/Object` for its own virtual methods on class receivers)
                    // may provide an unanalyzed override or concrete implementation.
                    if ty != "java/lang/Object"
                        || (!start_is_iface && is_object_virtual_method(name, desc))
                    {
                        has_unscanned_super_or_iface = true;
                    }
                    break;
                }
            }
        }

        // Fall back to interface default methods along the type and its superclasses,
        // applying the maximally specific superinterface rule (JVMS §5.4.3.3).
        let mut iface_visited = BTreeSet::new();
        let mut iface_stack: Vec<String> = Vec::new();
        for cls in class_chain.iter().rev() {
            if let Some(ifaces) = self.interfaces_of.get(cls) {
                for iface in ifaces.iter().rev() {
                    if !iface_visited.contains(iface) {
                        iface_stack.push(iface.clone());
                    }
                }
            }
        }

        let mut iface_candidates = Vec::new();
        while let Some(iface) = iface_stack.pop() {
            if !iface_visited.insert(iface.clone()) {
                continue;
            }
            let candidate = MethodId {
                class_name: iface.clone(),
                method_name: name.to_owned(),
                descriptor: desc.to_owned(),
            };
            if defined_methods.contains(&candidate) {
                iface_candidates.push(candidate);
            }
            if !self.super_of.contains_key(&iface) && !is_marker_jdk_interface(&iface) {
                has_unscanned_super_or_iface = true;
            }
            if let Some(parents) = self.interfaces_of.get(&iface) {
                for parent in parents.iter().rev() {
                    if !iface_visited.contains(parent) {
                        iface_stack.push(parent.clone());
                    }
                }
            }
        }

        let maximally_specific: Vec<MethodId> = iface_candidates
            .iter()
            .filter(|cand_i| {
                !iface_candidates.iter().any(|cand_j| {
                    cand_j.class_name != cand_i.class_name
                        && self.is_subclass_of(&cand_j.class_name, &cand_i.class_name)
                        && !self.is_subclass_of(&cand_i.class_name, &cand_j.class_name)
                })
            })
            .cloned()
            .collect();

        if maximally_specific.is_empty()
            && !start_is_iface
            && !self.abstract_classes.contains(start_type)
        {
            has_unscanned_super_or_iface = true;
        }

        (maximally_specific, has_unscanned_super_or_iface)
    }
}

/// Builds a whole-classpath [`ClassHierarchy`] from parsed `.class` views.
pub fn build_hierarchy(classes: &[ClassView<'_>]) -> ClassHierarchy {
    let mut hierarchy = ClassHierarchy::default();
    let mut concrete_classes = Vec::new();
    let mut seen = BTreeSet::new();

    for cv in classes {
        let name = cv.this_class.as_ref().to_owned();
        if !seen.insert(name.clone()) {
            continue;
        }
        let sup = cv.super_class.as_deref().map(str::to_owned);
        let ifaces: Vec<String> = cv.interfaces.iter().map(|s| s.as_ref().to_owned()).collect();

        if let Some(ref s) = sup {
            hierarchy
                .direct_subtypes
                .entry(s.clone())
                .or_default()
                .insert(name.clone());
        }
        for iface in &ifaces {
            hierarchy
                .direct_subtypes
                .entry(iface.clone())
                .or_default()
                .insert(name.clone());
        }

        hierarchy.super_of.insert(name.clone(), sup);
        hierarchy.interfaces_of.insert(name.clone(), ifaces);

        if (cv.access_flags & ACC_FINAL) != 0 {
            hierarchy.final_classes.insert(name.clone());
        }
        if (cv.access_flags & ACC_INTERFACE) != 0 {
            hierarchy.interface_classes.insert(name.clone());
            if cv.methods.iter().any(|m| {
                (m.access_flags & (ACC_ABSTRACT | ACC_STATIC)) == 0
                    && m.name.as_ref() != "<init>"
                    && m.name.as_ref() != "<clinit>"
            }) {
                hierarchy.default_method_interfaces.insert(name.clone());
            }
        } else if (cv.access_flags & ACC_ABSTRACT) != 0 {
            hierarchy.abstract_classes.insert(name.clone());
        }
        if (cv.access_flags & (ACC_INTERFACE | ACC_ABSTRACT)) == 0 {
            concrete_classes.push((name, cv.access_flags));
        }
    }

    for (name, flags) in concrete_classes {
        if (flags & ACC_FINAL) != 0 {
            hierarchy.effectively_final_classes.insert(name);
        }
    }

    hierarchy
}

const MAX_ATYPE_UNION: usize = 8;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum AType {
    #[default]
    Unset,
    Null,
    Class {
        name: String,
        exact: bool,
    },
    Union(BTreeSet<(String, bool)>),
    Unknown,
}

impl AType {
    fn from_internal_name(name: &str, hierarchy: &ClassHierarchy) -> Self {
        if name == "java/lang/Object" {
            Self::Unknown
        } else if name.starts_with('[') {
            Self::Class {
                name: name.to_owned(),
                exact: is_exact_array_descriptor(name),
            }
        } else {
            Self::Class {
                name: name.to_owned(),
                exact: hierarchy.final_classes.contains(name),
            }
        }
    }

    fn from_descriptor(desc: &str, hierarchy: &ClassHierarchy) -> Self {
        if let Some(cls) = desc.strip_prefix('L').and_then(|s| s.strip_suffix(';')) {
            Self::from_internal_name(cls, hierarchy)
        } else if desc.starts_with('[') {
            Self::Class {
                name: desc.to_owned(),
                exact: is_exact_array_descriptor(desc),
            }
        } else {
            Self::Unknown
        }
    }

    fn join(&mut self, other: &Self) -> bool {
        if self == other || matches!(other, Self::Unset) {
            return false;
        }
        if matches!(self, Self::Unknown) {
            return false;
        }
        if matches!(other, Self::Unknown) {
            *self = Self::Unknown;
            return true;
        }
        if matches!(self, Self::Unset) {
            *self = other.clone();
            return true;
        }
        // Null does not dispatch virtual methods; joining Null with Null stays Null,
        // and joining Null with Class/Union preserves the Class/Union type set.
        if matches!(other, Self::Null) {
            return false;
        }
        if matches!(self, Self::Null) {
            *self = other.clone();
            return true;
        }

        let mut set = BTreeSet::new();
        let insert_norm = |set: &mut BTreeSet<(String, bool)>, name: String, exact: bool| {
            if !exact {
                set.remove(&(name.clone(), true));
                set.insert((name, false));
            } else if !set.contains(&(name.clone(), false)) {
                set.insert((name, true));
            }
        };
        match self {
            Self::Class { name, exact } => {
                insert_norm(&mut set, name.clone(), *exact);
            }
            Self::Union(existing) => {
                for (n, e) in existing.iter() {
                    insert_norm(&mut set, n.clone(), *e);
                }
            }
            _ => {}
        }
        match other {
            Self::Class { name, exact } => {
                insert_norm(&mut set, name.clone(), *exact);
            }
            Self::Union(existing) => {
                for (n, e) in existing.iter() {
                    insert_norm(&mut set, n.clone(), *e);
                }
            }
            _ => {}
        }
        let next = if set.len() > MAX_ATYPE_UNION {
            Self::Unknown
        } else if set.len() == 1 {
            let (name, exact) = set.into_iter().next().expect("non-empty set");
            Self::Class { name, exact }
        } else {
            Self::Union(set)
        };
        if *self != next {
            *self = next;
            true
        } else {
            false
        }
    }
}

fn is_exact_array_descriptor(desc: &str) -> bool {
    let trimmed = desc.trim_start_matches('[');
    if trimmed.len() == 1 {
        return matches!(trimmed, "Z" | "B" | "C" | "S" | "I" | "J" | "F" | "D");
    }
    if let Some(cls) = trimmed.strip_prefix('L').and_then(|s| s.strip_suffix(';')) {
        is_known_final_pure_jdk_value_type(cls)
    } else {
        false
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum ConstStrSet {
    #[default]
    Unset,
    Exact(BTreeSet<String>),
    Unknown,
}

impl ConstStrSet {
    fn single(val: String) -> Self {
        let mut set = BTreeSet::new();
        set.insert(val);
        Self::Exact(set)
    }

    fn join(&mut self, other: &Self) -> bool {
        if self == other || matches!(other, Self::Unset) {
            return false;
        }
        if matches!(self, Self::Unknown) {
            return false;
        }
        if matches!(other, Self::Unknown) {
            *self = Self::Unknown;
            return true;
        }
        if matches!(self, Self::Unset) {
            *self = other.clone();
            return true;
        }
        if let (Self::Exact(dst), Self::Exact(src)) = (&mut *self, other) {
            let old_len = dst.len();
            dst.extend(src.iter().cloned());
            let new_len = dst.len();
            if new_len > MAX_ATYPE_UNION {
                *self = Self::Unknown;
                return true;
            }
            return new_len != old_len;
        }
        false
    }

    fn exact_non_empty(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::Exact(set) if !set.is_empty() => Some(set),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct AVal {
    param_bits: u64,
    is_this: bool,
    may_be_fresh: bool,
    may_be_non_fresh: bool,
    alloc_ids: u64,
    return_call_sites: BTreeSet<usize>,
    ty: AType,
    class_const: ConstStrSet,
    string_const: ConstStrSet,
    reflected_field_owner: ConstStrSet,
    reflected_field_name: ConstStrSet,
}

impl AVal {
    fn non_fresh() -> Self {
        Self {
            may_be_non_fresh: true,
            ty: AType::Unknown,
            class_const: ConstStrSet::Unknown,
            string_const: ConstStrSet::Unknown,
            reflected_field_owner: ConstStrSet::Unknown,
            reflected_field_name: ConstStrSet::Unknown,
            ..Self::default()
        }
    }

    fn null_val() -> Self {
        Self {
            may_be_non_fresh: true,
            ty: AType::Null,
            ..Self::default()
        }
    }

    fn fresh_alloc(alloc_bit: Option<u64>, ty: AType) -> Self {
        match alloc_bit {
            Some(bit) => Self {
                may_be_fresh: true,
                alloc_ids: bit,
                ty,
                class_const: ConstStrSet::Unknown,
                string_const: ConstStrSet::Unknown,
                reflected_field_owner: ConstStrSet::Unknown,
                reflected_field_name: ConstStrSet::Unknown,
                ..Self::default()
            },
            None => Self {
                may_be_non_fresh: true,
                ty,
                class_const: ConstStrSet::Unknown,
                string_const: ConstStrSet::Unknown,
                reflected_field_owner: ConstStrSet::Unknown,
                reflected_field_name: ConstStrSet::Unknown,
                ..Self::default()
            },
        }
    }

    fn call_result(site_idx: usize, alloc_bit: Option<u64>, is_external: bool, ty: AType) -> Self {
        let mut return_call_sites = BTreeSet::new();
        return_call_sites.insert(site_idx);
        Self {
            alloc_ids: alloc_bit.unwrap_or(0),
            return_call_sites,
            may_be_non_fresh: is_external || alloc_bit.is_none(),
            ty,
            class_const: ConstStrSet::Unknown,
            string_const: ConstStrSet::Unknown,
            reflected_field_owner: ConstStrSet::Unknown,
            reflected_field_name: ConstStrSet::Unknown,
            ..Self::default()
        }
    }

    fn is_strictly_this(&self) -> bool {
        self.is_this
            && !self.may_be_non_fresh
            && !self.may_be_fresh
            && self.param_bits == 0
            && self.alloc_ids == 0
            && self.return_call_sites.is_empty()
    }

    fn join(&mut self, other: &Self) -> bool {
        let old_bits = self.param_bits;
        let old_this = self.is_this;
        let old_fresh = self.may_be_fresh;
        let old_non_fresh = self.may_be_non_fresh;
        let old_alloc_ids = self.alloc_ids;
        let old_sites_len = self.return_call_sites.len();

        self.param_bits |= other.param_bits;
        self.is_this |= other.is_this;
        self.may_be_fresh |= other.may_be_fresh;
        self.may_be_non_fresh |= other.may_be_non_fresh;
        self.alloc_ids |= other.alloc_ids;
        self.return_call_sites
            .extend(other.return_call_sites.iter().copied());
        let ty_changed = self.ty.join(&other.ty);
        let cls_changed = self.class_const.join(&other.class_const);
        let str_changed = self.string_const.join(&other.string_const);
        let rf_owner_changed = self.reflected_field_owner.join(&other.reflected_field_owner);
        let rf_name_changed = self.reflected_field_name.join(&other.reflected_field_name);

        self.param_bits != old_bits
            || self.is_this != old_this
            || self.may_be_fresh != old_fresh
            || self.may_be_non_fresh != old_non_fresh
            || self.alloc_ids != old_alloc_ids
            || self.return_call_sites.len() != old_sites_len
            || ty_changed
            || cls_changed
            || str_changed
            || rf_owner_changed
            || rf_name_changed
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FrameState {
    stack: Vec<AVal>,
    locals: Vec<AVal>,
}

impl FrameState {
    fn join(&mut self, other: &Self) -> bool {
        let mut changed = false;
        if self.locals.len() < other.locals.len() {
            self.locals.resize_with(other.locals.len(), AVal::non_fresh);
            changed = true;
        }
        for (dst, src) in self.locals.iter_mut().zip(other.locals.iter()) {
            if dst.join(src) {
                changed = true;
            }
        }
        if self.stack.len() != other.stack.len() {
            // Mismatched stack height at a join point is normalized conservatively.
            let min_len = self.stack.len().min(other.stack.len());
            self.stack.truncate(min_len);
            for slot in &mut self.stack {
                let nf = AVal::non_fresh();
                if slot.join(&nf) {
                    changed = true;
                }
            }
            return changed;
        }
        for (dst, src) in self.stack.iter_mut().zip(other.stack.iter()) {
            if dst.join(src) {
                changed = true;
            }
        }
        changed
    }

    fn pop1(&mut self) -> AVal {
        self.stack.pop().unwrap_or_else(AVal::non_fresh)
    }

    fn pop_n(&mut self, n: usize) {
        for _ in 0..n {
            let _ = self.stack.pop();
        }
    }

    fn push1(&mut self, val: AVal) {
        self.stack.push(val);
    }

    fn push2_non_fresh(&mut self) {
        self.stack.push(AVal::non_fresh());
        self.stack.push(AVal::non_fresh());
    }

    fn get_local(&self, slot: usize) -> AVal {
        self.locals
            .get(slot)
            .cloned()
            .unwrap_or_else(AVal::non_fresh)
    }

    fn set_local(&mut self, slot: usize, val: AVal) {
        if slot >= self.locals.len() {
            self.locals.resize_with(slot + 1, AVal::non_fresh);
        }
        self.locals[slot] = val;
    }
}

type ChaTargetCache = BTreeMap<(String, String, String), (Vec<usize>, bool, bool)>;

#[derive(Clone, Debug, Default)]
struct ArgFlow {
    param_bits: u64,
    has_this: bool,
    alloc_ids: u64,
    call_sites: BTreeSet<usize>,
    is_ref: bool,
}

#[derive(Clone, Debug)]
struct CallArgFlow {
    site_idx: usize,
    owner: String,
    name: String,
    desc: String,
    /// Per-argument caller flow for descriptor positions `0..min(len, 64)`.
    args: Vec<ArgFlow>,
    /// Caller `param_bits` passed as the receiver (if instance call).
    receiver_param_bits: u64,
    /// Whether caller `this` is passed as the receiver (if instance call).
    receiver_has_this: bool,
    /// Local allocation IDs passed as the receiver (if instance call).
    receiver_alloc_ids: u64,
    /// Overflowed call sites passed as the receiver (when `alloc_ids == 0`).
    receiver_call_sites: BTreeSet<usize>,
    /// Synthetic allocation bit assigned to the reference return value of this call site.
    return_alloc_bit: Option<u64>,
    /// Resolved classpath callee indices for this call site.
    targets: Vec<usize>,
    /// True if the call targets an external/unknown method (not in classpath) or open-world owner.
    has_external_target: bool,
    /// True if this is `INVOKESPECIAL` to `<init>` of `self` or `super_class`.
    is_own_or_super_init: bool,
    /// External `<init>` owner if `is_own_or_super_init` is true.
    own_or_super_init_safe: bool,
    /// True if all external targets at this site are known non-escaping to arguments.
    external_args_safe: bool,
    /// True if this site is an `ObjectMethods` record bootstrap call.
    is_object_method_indy: bool,
    /// Callback kind if this site is `java/util/Objects.{hashCode,hash,equals,deepEquals,toString}`
    /// or `java/lang/String.valueOf(Object)`.
    objects_callback: Option<ObjectsCallbackKind>,
    /// Categorized `StringBuilder` / `StringBuffer` call site, if any.
    builder_kind: Option<StringBuilderMethodKind>,
    /// True when the site receiver is `java/lang/StringBuffer`.
    is_string_buffer_site: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ObjectsCallbackKind {
    HashCode,
    HashVarargs,
    Equals,
    DeepEquals,
    ToString,
    FillInStackTrace,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StringBuilderMethodKind {
    PureCtor,
    CharSeqCtor,
    PureReader,
    CompareOtherBuilder,
    MutatorSafeArgs,
    MutatorObjectArg(usize),
    MutatorCharSeqArg(usize),
    UnknownOrUnsafe,
}

impl StringBuilderMethodKind {
    fn is_ctor(self) -> bool {
        matches!(self, Self::PureCtor | Self::CharSeqCtor)
    }

    fn is_mutator(self) -> bool {
        matches!(
            self,
            Self::MutatorSafeArgs
                | Self::MutatorObjectArg(_)
                | Self::MutatorCharSeqArg(_)
                | Self::UnknownOrUnsafe
        )
    }

    fn obj_arg_pos(self) -> Option<usize> {
        match self {
            Self::MutatorObjectArg(pos) => Some(pos),
            _ => None,
        }
    }

    fn charseq_arg_pos(self) -> Option<usize> {
        match self {
            Self::CharSeqCtor => Some(0),
            Self::MutatorCharSeqArg(pos) => Some(pos),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IndyKind {
    PureBuiltIn,
    ObjectMethod { is_equals: bool },
    Lambda { is_instance_impl: bool },
    Unknown,
}

struct MethodAnalysisIR {
    id: MethodId,
    local_flags: u16,
    local_this_escapes: bool,
    local_arg_escape_mask: u16,
    local_arg_escape_bits: u64,
    local_escaped_alloc_ids: u64,
    local_escaped_call_sites: BTreeSet<usize>,
    returns_ref: bool,
    has_areturn: bool,
    returns_non_fresh: bool,
    returned_alloc_ids: u64,
    local_returned_param_bits: u64,
    local_returns_this: bool,
    return_call_sites: BTreeSet<usize>,
    call_sites: Vec<CallArgFlow>,
    all_callees: Vec<usize>,
    has_non_field_reads_shared: bool,
    has_non_field_writes_shared: bool,
    fresh_array_write_allocs: u64,
    fresh_array_read_allocs: u64,
    fresh_builder_mutated_allocs: u64,
    fresh_builder_read_allocs: u64,
    fresh_string_buffer_sync_allocs: u64,
    fresh_array_aastores: Vec<(u64, ArgFlow)>,
    field_reads: Vec<FieldId>,
    field_writes: Vec<(FieldId, bool)>,
    init_this_putfields: BTreeSet<FieldId>,
    init_non_this_putfields: BTreeSet<FieldId>,
    backward_edges: Vec<(usize, usize)>,
    cfg_normal_succs: Vec<Vec<usize>>,
    cfg_exc_succs: Vec<Vec<usize>>,
    instr_has_local_sync: Vec<bool>,
    instr_can_call_must_sync: Vec<bool>,
    instr_can_call_exc_must_sync: Vec<bool>,
    instr_may_exit_exc_uncaught: Vec<bool>,
    instr_is_normal_return: Vec<bool>,
    instr_callees: Vec<BTreeSet<usize>>,
    is_synchronized: bool,
    is_native: bool,
    is_abstract: bool,
    is_overridable: bool,
}

#[derive(Default)]
struct FieldWriteStats {
    written_in_own_clinit: bool,
    written_in_own_init: bool,
    written_outside: bool,
}

fn mark_val_escaped(
    val: &AVal,
    site_has_alloc_bit: &[bool],
    this_escapes: &mut bool,
    arg_bits: &mut u64,
    escaped_alloc_ids: &mut u64,
    escaped_call_sites: &mut BTreeSet<usize>,
) {
    if val.is_this {
        *this_escapes = true;
    }
    *arg_bits |= val.param_bits;
    *escaped_alloc_ids |= val.alloc_ids;
    for &cs in &val.return_call_sites {
        if !site_has_alloc_bit.get(cs).copied().unwrap_or(false) {
            escaped_call_sites.insert(cs);
        }
    }
}

fn is_ref_type_desc(desc: &str) -> bool {
    desc.starts_with('L') || desc.starts_with('[')
}

fn is_known_final_pure_jdk_value_type(cls: &str) -> bool {
    matches!(
        cls,
        "java/lang/String"
            | "java/lang/Boolean"
            | "java/lang/Byte"
            | "java/lang/Short"
            | "java/lang/Character"
            | "java/lang/Integer"
            | "java/lang/Long"
            | "java/lang/Float"
            | "java/lang/Double"
    )
}

fn is_pure_string_concat_param_desc(desc: &str) -> bool {
    !is_ref_type_desc(desc)
        || desc
            .strip_prefix('L')
            .and_then(|s| s.strip_suffix(';'))
            .is_some_and(is_known_final_pure_jdk_value_type)
}

fn record_callback_arg_flow(
    cb_site_idx: usize,
    arg_val: &AVal,
    site_has_alloc_bit: &[bool],
    call_site_visited: &mut [bool],
    observed_obj_arg0_ty: &mut BTreeMap<usize, AType>,
    call_sites: &mut [CallArgFlow],
) {
    call_site_visited[cb_site_idx] = true;
    observed_obj_arg0_ty
        .entry(cb_site_idx)
        .or_default()
        .join(&arg_val.ty);
    let cb_site = &mut call_sites[cb_site_idx];
    cb_site.receiver_param_bits |= arg_val.param_bits;
    cb_site.receiver_has_this |= arg_val.is_this;
    cb_site.receiver_alloc_ids |= arg_val.alloc_ids;
    for &cs in &arg_val.return_call_sites {
        if !site_has_alloc_bit.get(cs).copied().unwrap_or(false) {
            cb_site.receiver_call_sites.insert(cs);
        }
    }
}

fn superclass_reaches_root_cleanly(
    hierarchy: &ClassHierarchy,
    cls: &str,
    stop_at: fn(&str) -> bool,
    reject_object_root: bool,
) -> bool {
    let mut visited = BTreeSet::new();
    let mut cur = Some(cls.to_owned());
    while let Some(ty) = cur {
        if stop_at(&ty) && (!reject_object_root || !hierarchy.super_of.contains_key(&ty)) {
            return true;
        }
        if (reject_object_root && ty == "java/lang/Object")
            || !visited.insert(ty.clone())
            || !hierarchy.super_of.contains_key(&ty)
        {
            return false;
        }
        if let Some(ifaces) = hierarchy.interfaces_of.get(&ty) {
            for iface in ifaces {
                if !hierarchy.super_of.contains_key(iface)
                    && !matches!(
                        iface.as_str(),
                        "java/io/Serializable" | "java/lang/Cloneable" | "java/lang/Comparable"
                    )
                {
                    return false;
                }
            }
        }
        cur = hierarchy.super_of.get(&ty).and_then(|s| s.clone());
    }
    false
}

fn superclass_reaches_object_cleanly(hierarchy: &ClassHierarchy, cls: &str) -> bool {
    superclass_reaches_root_cleanly(hierarchy, cls, |ty| ty == "java/lang/Object", false)
}

fn inherits_only_object_method(hierarchy: &ClassHierarchy, cls: &str) -> bool {
    if hierarchy.interface_classes.contains(cls) || !hierarchy.final_classes.contains(cls) {
        return false;
    }
    superclass_reaches_object_cleanly(hierarchy, cls)
}

fn is_known_throwable_root(owner: &str) -> bool {
    matches!(
        owner,
        "java/lang/Throwable"
            | "java/lang/Exception"
            | "java/lang/RuntimeException"
            | "java/lang/Error"
    )
}

fn is_throwable_ctor_owner(hierarchy: &ClassHierarchy, owner: &str) -> bool {
    is_known_throwable_root(owner)
        || hierarchy.is_subclass_of(owner, "java/lang/Throwable")
        || hierarchy.is_subclass_of(owner, "java/lang/Exception")
        || hierarchy.is_subclass_of(owner, "java/lang/RuntimeException")
        || hierarchy.is_subclass_of(owner, "java/lang/Error")
        || (is_open_world_owner(owner)
            && (owner.ends_with("Throwable")
                || owner.ends_with("Exception")
                || owner.ends_with("Error")))
}

fn superclass_reaches_throwable_cleanly(hierarchy: &ClassHierarchy, cls: &str) -> bool {
    superclass_reaches_root_cleanly(hierarchy, cls, is_known_throwable_root, true)
}

fn inherits_only_throwable_fill_in_stack_trace(
    hierarchy: &ClassHierarchy,
    cls: &str,
) -> bool {
    if hierarchy.interface_classes.contains(cls) || !hierarchy.final_classes.contains(cls) {
        return false;
    }
    superclass_reaches_throwable_cleanly(hierarchy, cls)
}

fn external_call_may_return_receiver(
    owner: &str,
    _name: &str,
    desc: &str,
    external_args_safe: bool,
) -> bool {
    if !external_args_safe {
        return true;
    }
    if is_string_builder_or_buffer(owner) {
        return descriptor_return_type(desc) == format!("L{owner};");
    }
    owner == "java/lang/String"
}

fn is_object_virtual_method(name: &str, desc: &str) -> bool {
    matches!(
        (name, desc),
        ("getClass", "()Ljava/lang/Class;")
            | ("hashCode", "()I")
            | ("equals", "(Ljava/lang/Object;)Z")
            | ("clone", "()Ljava/lang/Object;")
            | ("toString", "()Ljava/lang/String;")
            | ("notify", "()V")
            | ("notifyAll", "()V")
            | ("wait", "()V" | "(J)V" | "(JI)V")
            | ("finalize", "()V")
    )
}

fn is_marker_jdk_interface(iface: &str) -> bool {
    matches!(
        iface,
        "java/io/Serializable"
            | "java/lang/Cloneable"
            | "java/util/RandomAccess"
            | "java/util/EventListener"
    )
}

fn is_open_world_owner(owner: &str) -> bool {
    owner.starts_with("java/")
        || owner.starts_with("javax/")
        || owner.starts_with("jdk/")
        || owner.starts_with("sun/")
        || owner.starts_with("com/sun/")
        || owner.starts_with("kotlin/")
        || owner.starts_with("kotlinx/")
        || owner.starts_with("scala/")
}

fn resolve_virtual_cached(
    hierarchy: &ClassHierarchy,
    method_index: &BTreeMap<MethodId, usize>,
    concrete_methods: &BTreeSet<MethodId>,
    cha_cache: &mut ChaTargetCache,
    owner: &str,
    name: &str,
    desc: &str,
) -> (Vec<usize>, bool, bool) {
    let key = (owner.to_owned(), name.to_owned(), desc.to_owned());
    if let Some(cached) = cha_cache.get(&key) {
        return cached.clone();
    }
    let (mids, mut has_external_candidate) =
        hierarchy.resolve_virtual_targets_with_external(owner, name, desc, concrete_methods);
    let mut resolved = Vec::new();
    for mid in mids {
        if let Some(&target_idx) = method_index.get(&mid) {
            resolved.push(target_idx);
        } else {
            has_external_candidate = true;
        }
    }
    let fanout_exceeded = resolved.len() > CHA_FANOUT_CAP;
    if fanout_exceeded {
        resolved.truncate(CHA_FANOUT_CAP);
    }
    cha_cache.insert(
        key,
        (resolved.clone(), fanout_exceeded, has_external_candidate),
    );
    (resolved, fanout_exceeded, has_external_candidate)
}

fn instr_syncs_normal(ir: &MethodAnalysisIR, idx: usize, flags: &[u16]) -> bool {
    ir.instr_has_local_sync.get(idx).copied().unwrap_or(false)
        || (ir.instr_can_call_must_sync.get(idx).copied().unwrap_or(false)
            && !ir.instr_callees[idx].is_empty()
            && ir.instr_callees[idx]
                .iter()
                .all(|&v| (flags[v] & FLAG_MUST_SYNC) != 0))
}

fn instr_syncs_exc(ir: &MethodAnalysisIR, idx: usize, must_sync_exc: &[bool]) -> bool {
    ir.instr_can_call_exc_must_sync
        .get(idx)
        .copied()
        .unwrap_or(false)
        && !ir.instr_callees[idx].is_empty()
        && ir.instr_callees[idx]
            .iter()
            .all(|&v| must_sync_exc.get(v).copied().unwrap_or(false))
}

fn opcode_may_throw_jvm_exception(opcode: u8) -> bool {
    matches!(
        opcode,
        OP_LDC
            | OP_LDC_W
            | OP_IALOAD..=OP_SALOAD
            | OP_IASTORE..=OP_SASTORE
            | OP_IDIV
            | OP_LDIV
            | OP_IREM
            | OP_LREM
            | OP_GETSTATIC
            | OP_PUTSTATIC
            | OP_GETFIELD
            | OP_PUTFIELD
            | OP_INVOKEVIRTUAL
            | OP_INVOKESPECIAL
            | OP_INVOKESTATIC
            | OP_INVOKEINTERFACE
            | OP_INVOKEDYNAMIC
            | OP_NEW
            | OP_NEWARRAY
            | OP_ANEWARRAY
            | OP_ARRAYLENGTH
            | OP_ATHROW
            | OP_CHECKCAST
            | OP_INSTANCEOF
            | OP_MONITORENTER
            | OP_MONITOREXIT
            | OP_MULTIANEWARRAY
    )
}

fn has_sync_free_path(
    ir: &MethodAnalysisIR,
    start: usize,
    target: usize,
    flags: &[u16],
    must_sync_exc: &[bool],
) -> bool {
    let n = ir.cfg_normal_succs.len();
    if start >= n || target >= n {
        return false;
    }
    if start == target && !instr_syncs_normal(ir, start, flags) {
        return true;
    }
    let mut visited = vec![false; n];
    let mut queue = VecDeque::new();
    visited[start] = true;
    queue.push_back(start);
    while let Some(u) = queue.pop_front() {
        // Normal-return `FLAG_MUST_SYNC` only seals normal CFG successors; exceptional edges
        // remain sync-free unless every exceptional exit of the callee is guaranteed synced.
        if !instr_syncs_normal(ir, u, flags) {
            for &next in &ir.cfg_normal_succs[u] {
                if next == target {
                    return true;
                }
                if !visited[next] {
                    visited[next] = true;
                    queue.push_back(next);
                }
            }
        }
        if !instr_syncs_exc(ir, u, must_sync_exc) {
            for &next in &ir.cfg_exc_succs[u] {
                if next == target {
                    return true;
                }
                if !visited[next] {
                    visited[next] = true;
                    queue.push_back(next);
                }
            }
        }
    }
    false
}

fn method_must_sync_on_all_normal_returns(
    ir: &MethodAnalysisIR,
    flags: &[u16],
    must_sync_exc: &[bool],
) -> bool {
    if ir.is_native || ir.is_abstract {
        return false;
    }
    if ir.is_synchronized {
        return true;
    }
    if ir.cfg_normal_succs.is_empty() || !ir.instr_is_normal_return.iter().any(|&r| r) {
        return false;
    }

    // 1. Check whether any normal return is reachable from entry `0` without crossing a
    //    sync-blocking edge (`syncs_normal` for normal edges, `syncs_exc` for catch edges).
    let mut visited = vec![false; ir.cfg_normal_succs.len()];
    let mut queue = VecDeque::new();
    visited[0] = true;
    queue.push_back(0usize);
    while let Some(u) = queue.pop_front() {
        if ir.instr_is_normal_return[u] {
            return false;
        }
        if !instr_syncs_normal(ir, u, flags) {
            for &next in &ir.cfg_normal_succs[u] {
                if !visited[next] {
                    visited[next] = true;
                    queue.push_back(next);
                }
            }
        }
        if !instr_syncs_exc(ir, u, must_sync_exc) {
            for &next in &ir.cfg_exc_succs[u] {
                if !visited[next] {
                    visited[next] = true;
                    queue.push_back(next);
                }
            }
        }
    }

    // 2. Require at least one normal return reachable from entry `0` overall so throw-only or
    //    infinite-loop methods with no normal returning path are not vacuously marked MUST_SYNC.
    let mut visited = vec![false; ir.cfg_normal_succs.len()];
    let mut queue = VecDeque::new();
    visited[0] = true;
    queue.push_back(0usize);
    while let Some(u) = queue.pop_front() {
        if ir.instr_is_normal_return[u] {
            return true;
        }
        for &next in ir
            .cfg_normal_succs[u]
            .iter()
            .chain(ir.cfg_exc_succs[u].iter())
        {
            if !visited[next] {
                visited[next] = true;
                queue.push_back(next);
            }
        }
    }
    false
}

fn method_must_sync_on_all_exc_exits(
    ir: &MethodAnalysisIR,
    method_flags: u16,
    flags: &[u16],
    must_sync_exc: &[bool],
) -> bool {
    if ir.is_native || ir.is_abstract {
        return false;
    }
    if ir.is_synchronized {
        return true;
    }
    if ir.cfg_normal_succs.is_empty() || (method_flags & (FLAG_HAS_SYNC | FLAG_MUST_SYNC)) == 0 {
        return false;
    }
    let mut visited = vec![false; ir.cfg_normal_succs.len()];
    let mut queue = VecDeque::new();
    let mut saw_sync_barrier = false;
    visited[0] = true;
    queue.push_back(0usize);
    while let Some(u) = queue.pop_front() {
        let normal_synced = instr_syncs_normal(ir, u, flags);
        let exc_synced = instr_syncs_exc(ir, u, must_sync_exc);
        if normal_synced || exc_synced {
            saw_sync_barrier = true;
        }
        if ir.instr_is_normal_return[u] {
            return false;
        }
        if !exc_synced && ir.instr_may_exit_exc_uncaught[u] {
            return false;
        }
        if !normal_synced {
            for &next in &ir.cfg_normal_succs[u] {
                if !visited[next] {
                    visited[next] = true;
                    queue.push_back(next);
                }
            }
        }
        if !exc_synced {
            for &next in &ir.cfg_exc_succs[u] {
                if !visited[next] {
                    visited[next] = true;
                    queue.push_back(next);
                }
            }
        }
    }
    saw_sync_barrier
}

fn is_two_slot_type(desc: &str) -> bool {
    desc == "J" || desc == "D"
}

fn is_ref_return_type(desc: &str) -> bool {
    let ret = descriptor_return_type(desc);
    ret.starts_with('L') || ret.starts_with('[')
}

/// Resolves a field reference following JVMS §5.4.3.2 recursive DFS:
/// 1. the class/interface `C` itself,
/// 2. `C`'s direct superinterfaces recursively in declaration order,
/// 3. `C`'s superclass `S` recursively.
fn resolve_declared_field<'a>(
    hierarchy: &'a ClassHierarchy,
    declared_fields: &BTreeMap<FieldId, u16>,
    owner: &'a str,
    name: &str,
    desc: &str,
) -> FieldId {
    fn resolve_in_interfaces<'a>(
        hierarchy: &'a ClassHierarchy,
        declared_fields: &BTreeMap<FieldId, u16>,
        roots: &'a [String],
        name: &str,
        desc: &str,
        visited: &mut BTreeSet<&'a str>,
    ) -> Option<FieldId> {
        let mut stack: Vec<&'a str> = roots.iter().rev().map(String::as_str).collect();
        while let Some(iface) = stack.pop() {
            if !visited.insert(iface) {
                continue;
            }
            let fid = FieldId {
                owner: iface.to_owned(),
                name: name.to_owned(),
                descriptor: desc.to_owned(),
            };
            if declared_fields.contains_key(&fid) {
                return Some(fid);
            }
            if let Some(parents) = hierarchy.interfaces_of.get(iface) {
                for parent in parents.iter().rev() {
                    if !visited.contains(parent.as_str()) {
                        stack.push(parent.as_str());
                    }
                }
            }
        }
        None
    }

    let mut visited: BTreeSet<&'a str> = BTreeSet::new();
    let mut cur: Option<&'a str> = Some(owner);
    while let Some(ty) = cur {
        if !visited.insert(ty) {
            break;
        }
        let fid = FieldId {
            owner: ty.to_owned(),
            name: name.to_owned(),
            descriptor: desc.to_owned(),
        };
        if declared_fields.contains_key(&fid) {
            return fid;
        }
        if let Some(ifaces) = hierarchy.interfaces_of.get(ty) {
            if let Some(found) =
                resolve_in_interfaces(hierarchy, declared_fields, ifaces, name, desc, &mut visited)
            {
                return found;
            }
        }
        cur = hierarchy.super_of.get(ty).and_then(|s| s.as_deref());
    }

    FieldId {
        owner: owner.to_owned(),
        name: name.to_owned(),
        descriptor: desc.to_owned(),
    }
}

#[derive(Default)]
struct VarHandleIneligibility {
    classes: BTreeSet<String>,
    fields: BTreeSet<(String, String)>,
    field_names: BTreeSet<String>,
    all_non_final: bool,
}

fn collect_ancestors_including_self(hierarchy: &ClassHierarchy, start: &str) -> Vec<String> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    visited.insert(start.to_owned());
    queue.push_back(start.to_owned());
    let mut out = Vec::new();
    while let Some(ty) = queue.pop_front() {
        out.push(ty.clone());
        if let Some(Some(sup)) = hierarchy.super_of.get(&ty) {
            if visited.insert(sup.clone()) {
                queue.push_back(sup.clone());
            }
        }
        if let Some(ifaces) = hierarchy.interfaces_of.get(&ty) {
            for iface in ifaces {
                if visited.insert(iface.clone()) {
                    queue.push_back(iface.clone());
                }
            }
        }
    }
    out
}

fn has_missing_non_object_super(hierarchy: &ClassHierarchy, start: &str) -> bool {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    visited.insert(start.to_owned());
    queue.push_back(start.to_owned());
    while let Some(ty) = queue.pop_front() {
        if ty == "java/lang/Object" {
            continue;
        }
        let Some(sup_opt) = hierarchy.super_of.get(&ty) else {
            return true;
        };
        if let Some(sup) = sup_opt {
            if visited.insert(sup.clone()) {
                queue.push_back(sup.clone());
            }
        }
        if let Some(ifaces) = hierarchy.interfaces_of.get(&ty) {
            for iface in ifaces {
                if visited.insert(iface.clone()) {
                    queue.push_back(iface.clone());
                }
            }
        }
    }
    false
}

fn resolve_varhandle_target_fields(
    hierarchy: &ClassHierarchy,
    declared_fields: &BTreeMap<FieldId, u16>,
    start_cls: &str,
    field_name: &str,
) -> (Vec<(String, String)>, bool) {
    let ancestors = collect_ancestors_including_self(hierarchy, start_cls);
    let ancestor_set: BTreeSet<&str> = ancestors.iter().map(String::as_str).collect();
    let mut matches = Vec::new();
    for fid in declared_fields.keys() {
        if fid.name == field_name && ancestor_set.contains(fid.owner.as_str()) {
            matches.push((fid.owner.clone(), fid.name.clone()));
        }
    }
    let incomplete_hierarchy = has_missing_non_object_super(hierarchy, start_cls);
    (matches, incomplete_hierarchy)
}

fn record_varhandle_lookup_target(
    hierarchy: &ClassHierarchy,
    declared_fields: &BTreeMap<FieldId, u16>,
    cls_const: &ConstStrSet,
    name_const: &ConstStrSet,
    ineligible: &mut VarHandleIneligibility,
) {
    match (cls_const.exact_non_empty(), name_const.exact_non_empty()) {
        (Some(classes), Some(names)) => {
            for cls in classes {
                for name in names {
                    let (resolved, incomplete_hierarchy) =
                        resolve_varhandle_target_fields(hierarchy, declared_fields, cls, name);
                    if !resolved.is_empty() {
                        ineligible.fields.extend(resolved);
                    }
                    if incomplete_hierarchy {
                        ineligible.field_names.insert(name.clone());
                    }
                }
            }
        }
        (Some(classes), None) => {
            for cls in classes {
                ineligible
                    .classes
                    .extend(collect_ancestors_including_self(hierarchy, cls));
            }
        }
        (None, Some(names)) => {
            ineligible.field_names.extend(names.iter().cloned());
        }
        (None, None) => {
            ineligible.all_non_final = true;
        }
    }
}

fn varhandle_lookup_arg_positions(owner: &str, name: &str, param_count: usize) -> Option<(Option<usize>, Option<usize>, bool)> {
    if owner == "java/lang/invoke/MethodHandles$Lookup" {
        match name {
            "findVarHandle" | "findStaticVarHandle" | "findSetter" | "findStaticSetter" => {
                return Some((Some(0), Some(1), false));
            }
            "unreflectVarHandle" | "unreflectSetter" => {
                return Some((Some(0), Some(0), true));
            }
            _ => {}
        }
    } else if matches!(
        owner,
        "java/util/concurrent/atomic/AtomicReferenceFieldUpdater"
            | "java/util/concurrent/atomic/AtomicIntegerFieldUpdater"
            | "java/util/concurrent/atomic/AtomicLongFieldUpdater"
    ) && name == "newUpdater"
    {
        let fname_idx = if owner.ends_with("AtomicReferenceFieldUpdater") && param_count >= 3 {
            Some(2)
        } else if param_count >= 2 {
            Some(1)
        } else {
            None
        };
        return Some((Some(0), fname_idx, false));
    }
    None
}

fn resolve_static_or_special_method_with_owner(
    hierarchy: &ClassHierarchy,
    method_index: &BTreeMap<MethodId, usize>,
    owner: &str,
    name: &str,
    desc: &str,
) -> Option<(usize, String)> {
    let mut visited = BTreeSet::new();
    let mut cur = Some(owner.to_owned());
    while let Some(ty) = cur {
        if !visited.insert(ty.clone()) {
            break;
        }
        let mid = MethodId {
            class_name: ty.clone(),
            method_name: name.to_owned(),
            descriptor: desc.to_owned(),
        };
        if let Some(&idx) = method_index.get(&mid) {
            return Some((idx, ty));
        }
        cur = hierarchy.super_of.get(&ty).and_then(|s| s.clone());
    }
    None
}

fn resolve_static_or_special_method(
    hierarchy: &ClassHierarchy,
    method_index: &BTreeMap<MethodId, usize>,
    owner: &str,
    name: &str,
    desc: &str,
) -> Option<usize> {
    resolve_static_or_special_method_with_owner(hierarchy, method_index, owner, name, desc)
        .map(|(idx, _)| idx)
}

fn collect_default_superinterfaces<I>(roots: I, hierarchy: &ClassHierarchy) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    let mut iface_queue: VecDeque<String> = roots.into_iter().collect();
    let mut iface_visited = BTreeSet::new();
    let mut out = Vec::new();
    while let Some(iface) = iface_queue.pop_front() {
        if !iface_visited.insert(iface.clone()) {
            continue;
        }
        if hierarchy.default_method_interfaces.contains(&iface) {
            out.push(iface.clone());
        }
        if let Some(parents) = hierarchy.interfaces_of.get(&iface) {
            for parent in parents {
                if !iface_visited.contains(parent) {
                    iface_queue.push_back(parent.clone());
                }
            }
        }
    }
    out
}

fn insert_clinit_if_present(
    class_name: &str,
    method_index: &BTreeMap<MethodId, usize>,
    all_callees_set: &mut BTreeSet<usize>,
) {
    let mid = MethodId {
        class_name: class_name.to_owned(),
        method_name: "<clinit>".to_owned(),
        descriptor: "()V".to_owned(),
    };
    if let Some(&idx) = method_index.get(&mid) {
        all_callees_set.insert(idx);
    }
}

fn already_initialized_classes(class_name: &str, hierarchy: &ClassHierarchy) -> BTreeSet<String> {
    let mut init = BTreeSet::new();
    let mut iface_roots = Vec::new();
    let is_iface = hierarchy.interface_classes.contains(class_name);
    let mut cur = Some(class_name.to_owned());
    while let Some(ty) = cur {
        if !init.insert(ty.clone()) {
            break;
        }
        if !is_iface {
            if let Some(ifaces) = hierarchy.interfaces_of.get(&ty) {
                iface_roots.extend(ifaces.iter().cloned());
            }
        }
        cur = hierarchy.super_of.get(&ty).and_then(|s| s.clone());
    }
    if !is_iface {
        for iface in collect_default_superinterfaces(iface_roots, hierarchy) {
            init.insert(iface);
        }
    }
    init
}

fn record_clinit_callees(
    decl_class: &str,
    hierarchy: &ClassHierarchy,
    method_index: &BTreeMap<MethodId, usize>,
    already_initialized: &BTreeSet<String>,
    all_callees_set: &mut BTreeSet<usize>,
) {
    if already_initialized.contains(decl_class) {
        return;
    }
    if hierarchy.interface_classes.contains(decl_class) {
        insert_clinit_if_present(decl_class, method_index, all_callees_set);
        return;
    }
    let mut visited = BTreeSet::new();
    let mut iface_roots = Vec::new();
    let mut cur = Some(decl_class.to_owned());
    while let Some(ty) = cur {
        if !visited.insert(ty.clone()) || already_initialized.contains(&ty) {
            break;
        }
        insert_clinit_if_present(&ty, method_index, all_callees_set);
        if let Some(ifaces) = hierarchy.interfaces_of.get(&ty) {
            iface_roots.extend(ifaces.iter().cloned());
        }
        cur = hierarchy.super_of.get(&ty).and_then(|s| s.clone());
    }
    for iface in collect_default_superinterfaces(iface_roots, hierarchy) {
        if !already_initialized.contains(&iface) {
            insert_clinit_if_present(&iface, method_index, all_callees_set);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ExternalCallClassification {
    flags: u16,
    args_safe: bool,
    must_sync: bool,
}

fn atomic_sync_class(name: &str, _desc: &str) -> (bool, bool) {
    // Plain access modes and Object/init utilities provide NO cross-thread synchronization.
    if matches!(
        name,
        "getPlain"
            | "setPlain"
            | "weakCompareAndSetPlain"
            | "<init>"
            | "length"
            | "toString"
            | "hashCode"
            | "equals"
    ) {
        return (false, false);
    }
    // Strong/ordered atomic ops guarantee inter-thread ordering (`FLAG_HAS_SYNC` + `must_sync`).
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
    ) {
        return (true, true);
    }
    // Weak/opaque accesses (`getOpaque`, `setOpaque`, `lazySet`, `weakCompareAndSet*`, unknown):
    // record possible sync (`FLAG_HAS_SYNC`) without establishing mandatory sync (`must_sync = false`).
    (true, false)
}

fn varhandle_sync_class(name: &str, _desc: &str) -> (bool, bool) {
    if matches!(
        name,
        "get"
            | "set"
            | "getPlain"
            | "setPlain"
            | "weakCompareAndSetPlain"
            | "<init>"
            | "toString"
            | "hashCode"
            | "equals"
            | "varType"
            | "coordinateTypes"
            | "accessModeType"
            | "isAccessModeSupported"
    ) {
        return (false, false);
    }
    if matches!(
        name,
        "getOpaque"
            | "setOpaque"
            | "weakCompareAndSet"
            | "weakCompareAndSetAcquire"
            | "weakCompareAndSetRelease"
            | "weakCompareAndSetVolatile"
    ) {
        return (true, false);
    }
    if name.starts_with("set")
        || name.starts_with("compareAnd")
        || matches!(name, "getVolatile" | "getAcquire")
        || name.starts_with("getAnd")
        || name.ends_with("Fence")
    {
        return (true, true);
    }
    (false, false)
}

fn is_object_util_method(name: &str, desc: &str) -> bool {
    matches!(
        (name, desc),
        ("<init>", _)
            | ("toString", "()Ljava/lang/String;")
            | ("hashCode", "()I")
            | ("equals", "(Ljava/lang/Object;)Z")
            | ("getClass", "()Ljava/lang/Class;")
    )
}

fn is_rw_lock_owner(hierarchy: &ClassHierarchy, owner: &str) -> bool {
    matches!(
        owner,
        "java/util/concurrent/locks/ReadWriteLock"
            | "java/util/concurrent/locks/ReentrantReadWriteLock"
    ) || hierarchy.is_subclass_of(owner, "java/util/concurrent/locks/ReadWriteLock")
        || hierarchy.is_subclass_of(owner, "java/util/concurrent/locks/ReentrantReadWriteLock")
}

fn is_lock_interface_owner(hierarchy: &ClassHierarchy, owner: &str) -> bool {
    matches!(
        owner,
        "java/util/concurrent/locks/Lock"
            | "java/util/concurrent/locks/ReentrantLock"
            | "java/util/concurrent/locks/ReentrantReadWriteLock$ReadLock"
            | "java/util/concurrent/locks/ReentrantReadWriteLock$WriteLock"
    ) || hierarchy.is_subclass_of(owner, "java/util/concurrent/locks/Lock")
        || hierarchy.is_subclass_of(owner, "java/util/concurrent/locks/ReentrantLock")
}

fn is_stamped_lock_owner(hierarchy: &ClassHierarchy, owner: &str) -> bool {
    owner == "java/util/concurrent/locks/StampedLock"
        || hierarchy.is_subclass_of(owner, "java/util/concurrent/locks/StampedLock")
}

fn is_condition_owner(hierarchy: &ClassHierarchy, owner: &str) -> bool {
    owner == "java/util/concurrent/locks/Condition"
        || owner == "java/util/concurrent/locks/AbstractQueuedSynchronizer$ConditionObject"
        || owner == "java/util/concurrent/locks/AbstractQueuedLongSynchronizer$ConditionObject"
        || hierarchy.is_subclass_of(owner, "java/util/concurrent/locks/Condition")
}

/// Classifies synchronization semantics `(has_sync, must_sync)` for an external call by
/// `(owner, name, desc)`, reserving `must_sync` strictly for operations that guarantee
/// inter-thread synchronization along every normal return path.
fn classify_external_sync(
    hierarchy: &ClassHierarchy,
    owner: &str,
    name: &str,
    desc: &str,
) -> (bool, bool) {
    if (matches!(name, "wait" | "notify" | "notifyAll")
        && matches!(desc, "()V" | "(J)V" | "(JI)V"))
        && (name != "wait" || desc == "()V" || desc == "(J)V" || desc == "(JI)V")
    {
        if name == "wait" || (name == "notify" || name == "notifyAll") && desc == "()V" {
            return (true, true);
        }
    }

    if owner.starts_with("java/util/concurrent/atomic/") {
        return atomic_sync_class(name, desc);
    }
    if owner == "java/lang/invoke/VarHandle"
        || hierarchy.is_subclass_of(owner, "java/lang/invoke/VarHandle")
    {
        return varhandle_sync_class(name, desc);
    }

    // StampedLock before Lock/ReadWriteLock so StampedLock.readLock()J / writeLock()J
    // are not confused with ReadWriteLock.readLock()L.../Lock; accessors.
    if is_stamped_lock_owner(hierarchy, owner) {
        if is_object_util_method(name, desc)
            || matches!(
                (name, desc),
                (
                    "asReadLock",
                    "()Ljava/util/concurrent/locks/Lock;"
                ) | (
                    "asWriteLock",
                    "()Ljava/util/concurrent/locks/Lock;"
                ) | (
                    "asReadWriteLock",
                    "()Ljava/util/concurrent/locks/ReadWriteLock;"
                ) | (
                    "isLockStamp" | "isOptimisticReadStamp" | "isWriteLockStamp" | "isReadLockStamp",
                    "(J)Z"
                )
            )
        {
            return (false, false);
        }
        return match (name, desc) {
            (
                "readLock" | "writeLock" | "readLockInterruptibly" | "writeLockInterruptibly",
                "()J",
            )
            | ("unlock" | "unlockRead" | "unlockWrite", "(J)V") => (true, true),
            _ => (true, false),
        };
    }

    if is_rw_lock_owner(hierarchy, owner) {
        if is_object_util_method(name, desc)
            || matches!(name, "isFair" | "getOwner")
            || (matches!(name, "readLock" | "writeLock") && desc.starts_with("()L"))
        {
            return (false, false);
        }
        return (true, false);
    }

    if is_lock_interface_owner(hierarchy, owner) {
        if is_object_util_method(name, desc)
            || matches!(name, "newCondition" | "isFair" | "getOwner")
        {
            return (false, false);
        }
        return match (name, desc) {
            ("lock" | "lockInterruptibly" | "unlock", "()V") => (true, true),
            ("tryLock", "()Z" | "(JLjava/util/concurrent/TimeUnit;)Z") => (true, false),
            _ => (true, false),
        };
    }

    if is_condition_owner(hierarchy, owner) {
        if is_object_util_method(name, desc) {
            return (false, false);
        }
        return match (name, desc) {
            ("await" | "awaitUninterruptibly" | "signal" | "signalAll", "()V")
            | ("awaitNanos", "(J)J")
            | ("await", "(JLjava/util/concurrent/TimeUnit;)Z")
            | ("awaitUntil", "(Ljava/util/Date;)Z") => (true, true),
            _ => (true, false),
        };
    }

    if owner == "java/util/concurrent/locks/LockSupport" {
        return match (name, desc) {
            (
                "park",
                "()V" | "(Ljava/lang/Object;)V",
            )
            | (
                "parkNanos" | "parkUntil",
                "(J)V" | "(Ljava/lang/Object;J)V",
            )
            | ("unpark", "(Ljava/lang/Thread;)V") => (true, true),
            ("getBlocker", "(Ljava/lang/Thread;)Ljava/lang/Object;")
            | ("setCurrentBlocker", "(Ljava/lang/Object;)V") => (true, false),
            _ => (false, false),
        };
    }

    if owner.starts_with("java/util/concurrent/locks/") {
        if is_object_util_method(name, desc)
            || matches!(name, "getExclusiveOwnerThread" | "setExclusiveOwnerThread")
        {
            return (false, false);
        }
        return match name {
            "acquire"
            | "acquireInterruptibly"
            | "acquireShared"
            | "acquireSharedInterruptibly"
            | "release"
            | "releaseShared"
            | "compareAndSetState"
            | "setState" => (true, true),
            _ => (true, false),
        };
    }

    let is_blocking_queue_owner = matches!(
        owner,
        "java/util/concurrent/BlockingQueue"
            | "java/util/concurrent/BlockingDeque"
            | "java/util/concurrent/TransferQueue"
            | "java/util/concurrent/ArrayBlockingQueue"
            | "java/util/concurrent/LinkedBlockingQueue"
            | "java/util/concurrent/LinkedBlockingDeque"
            | "java/util/concurrent/PriorityBlockingQueue"
            | "java/util/concurrent/SynchronousQueue"
            | "java/util/concurrent/DelayQueue"
            | "java/util/concurrent/LinkedTransferQueue"
    ) || hierarchy.is_subclass_of(owner, "java/util/concurrent/BlockingQueue");
    if is_blocking_queue_owner {
        if is_object_util_method(name, desc) {
            return (false, false);
        }
        return match name {
            "put" | "putFirst" | "putLast" | "take" | "takeFirst" | "takeLast" | "transfer" => {
                (true, true)
            }
            _ => (true, false),
        };
    }

    let is_executor_owner = matches!(
        owner,
        "java/util/concurrent/Executor"
            | "java/util/concurrent/ExecutorService"
            | "java/util/concurrent/ScheduledExecutorService"
            | "java/util/concurrent/ForkJoinPool"
            | "java/util/concurrent/ThreadPoolExecutor"
            | "java/util/concurrent/ScheduledThreadPoolExecutor"
    ) || hierarchy.is_subclass_of(owner, "java/util/concurrent/Executor")
        || hierarchy.is_subclass_of(owner, "java/util/concurrent/ExecutorService")
        || hierarchy.is_subclass_of(owner, "java/util/concurrent/ForkJoinPool");
    if is_executor_owner {
        if is_object_util_method(name, desc) {
            return (false, false);
        }
        return match name {
            "execute" | "submit" | "invokeAll" | "invokeAny" | "invoke" | "shutdown"
            | "shutdownNow" | "close" => (true, true),
            _ => (true, false),
        };
    }

    let is_structured_task_scope = owner.starts_with("java/util/concurrent/StructuredTaskScope")
        || hierarchy.is_subclass_of(owner, "java/util/concurrent/StructuredTaskScope");
    if is_structured_task_scope {
        if is_object_util_method(name, desc) {
            return (false, false);
        }
        return match name {
            "fork" | "join" | "shutdown" | "close" | "ensureOwnerAndJoined" => (true, true),
            _ => (true, false),
        };
    }

    if owner == "java/util/concurrent/CountDownLatch" {
        if is_object_util_method(name, desc) {
            return (false, false);
        }
        return match (name, desc) {
            ("await" | "countDown", "()V") => (true, true),
            _ => (true, false),
        };
    }

    if owner == "java/util/concurrent/Semaphore" {
        if is_object_util_method(name, desc) || name == "isFair" {
            return (false, false);
        }
        return match name {
            "acquire" | "acquireUninterruptibly" | "release" => (true, true),
            _ => (true, false),
        };
    }

    if owner == "java/util/concurrent/CyclicBarrier" {
        if is_object_util_method(name, desc) || name == "getParties" {
            return (false, false);
        }
        return match name {
            "await" | "reset" => (true, true),
            _ => (true, false),
        };
    }

    if owner == "java/util/concurrent/Phaser" {
        if is_object_util_method(name, desc) {
            return (false, false);
        }
        return match name {
            "arrive"
            | "arriveAndDeregister"
            | "arriveAndAwaitAdvance"
            | "awaitAdvance"
            | "awaitAdvanceInterruptibly"
            | "register"
            | "bulkRegister"
            | "forceTermination" => (true, true),
            _ => (true, false),
        };
    }

    if owner == "java/util/concurrent/CompletableFuture" {
        if is_object_util_method(name, desc) {
            return (false, false);
        }
        if matches!(
            name,
            "get" | "join" | "complete" | "completeExceptionally" | "obtrudeValue" | "obtrudeException"
        ) || name.ends_with("Async")
        {
            return (true, true);
        }
        return (true, false);
    }

    if owner == "sun/misc/Unsafe" || owner == "jdk/internal/misc/Unsafe" {
        if name.ends_with("Volatile")
            || name.ends_with("Release")
            || name.ends_with("Acquire")
            || name.starts_with("compareAnd")
            || name.starts_with("getAnd")
            || name.ends_with("Fence")
            || matches!(name, "park" | "unpark" | "monitorEnter" | "monitorExit")
        {
            return (true, true);
        }
        if name.starts_with("putOrdered") || name.ends_with("Opaque") {
            return (true, false);
        }
        return (false, false);
    }

    if hierarchy.is_subclass_of(owner, "java/lang/Thread") {
        return match (name, desc) {
            ("start", "()V")
            | ("join", "()V" | "(J)V" | "(JI)V")
            | ("sleep", "(J)V" | "(JI)V" | "(Ljava/time/Duration;)V")
            | ("startVirtualThread", "(Ljava/lang/Runnable;)Ljava/lang/Thread;") => (true, true),
            ("join", "(Ljava/time/Duration;)Z") => (true, false),
            _ => (false, false),
        };
    }

    if owner.starts_with("java/lang/Thread$Builder") {
        return match name {
            "start" => (true, true),
            _ => (false, false),
        };
    }

    (false, false)
}

fn classify_external_call(
    hierarchy: &ClassHierarchy,
    owner: &str,
    name: &str,
    desc: &str,
) -> ExternalCallClassification {
    let mut flags = 0u16;

    let is_varhandle_owner =
        owner == "java/lang/invoke/VarHandle" || hierarchy.is_subclass_of(owner, "java/lang/invoke/VarHandle");
    let is_unsafe_owner = owner == "sun/misc/Unsafe" || owner == "jdk/internal/misc/Unsafe";
    let is_executor_owner = matches!(
        owner,
        "java/util/concurrent/Executor"
            | "java/util/concurrent/ExecutorService"
            | "java/util/concurrent/ForkJoinPool"
    ) || hierarchy.is_subclass_of(owner, "java/util/concurrent/Executor")
        || hierarchy.is_subclass_of(owner, "java/util/concurrent/ExecutorService")
        || hierarchy.is_subclass_of(owner, "java/util/concurrent/ForkJoinPool");
    let is_structured_task_scope =
        owner.starts_with("java/util/concurrent/StructuredTaskScope")
            || hierarchy.is_subclass_of(owner, "java/util/concurrent/StructuredTaskScope");

    // HAS_SYNC vs MUST_SYNC
    let (has_sync, must_sync) = classify_external_sync(hierarchy, owner, name, desc);
    if has_sync {
        flags |= FLAG_HAS_SYNC;
    }

    // HAS_ENV_OR_CLOCK
    if (owner == "java/lang/System"
        && matches!(
            name,
            "nanoTime" | "currentTimeMillis" | "getenv" | "getProperty" | "getProperties"
        ))
        || (owner == "java/lang/Boolean" && name == "getBoolean" && desc == "(Ljava/lang/String;)Z")
        || (owner == "java/lang/Integer"
            && name == "getInteger"
            && matches!(
                desc,
                "(Ljava/lang/String;)Ljava/lang/Integer;"
                    | "(Ljava/lang/String;I)Ljava/lang/Integer;"
                    | "(Ljava/lang/String;Ljava/lang/Integer;)Ljava/lang/Integer;"
            ))
        || (owner == "java/lang/Long"
            && name == "getLong"
            && matches!(
                desc,
                "(Ljava/lang/String;)Ljava/lang/Long;"
                    | "(Ljava/lang/String;J)Ljava/lang/Long;"
                    | "(Ljava/lang/String;Ljava/lang/Long;)Ljava/lang/Long;"
            ))
        || (owner == "java/time/Instant" && name == "now")
        || owner == "java/time/Clock"
        || owner.starts_with("java/time/Clock$")
        || (owner.starts_with("java/time/LocalDate") && name == "now")
        || (owner == "java/time/ZonedDateTime" && name == "now")
        || (owner == "java/util/Date" && name == "<init>" && desc == "()V")
        || owner == "java/util/Random"
        || owner == "java/util/concurrent/ThreadLocalRandom"
        || owner == "java/security/SecureRandom"
        || (owner == "java/util/UUID" && name == "randomUUID")
        || (owner == "java/net/InetAddress" && name == "getLocalHost")
        || (owner == "java/io/File" && name.starts_with("list"))
        || (owner == "java/nio/file/Files" && name == "list")
        || (matches!(owner, "java/lang/Math" | "java/lang/StrictMath")
            && name == "random"
            && desc == "()D")
    {
        flags |= FLAG_HAS_ENV_OR_CLOCK;
    }

    // WRITES_SHARED for mutating JDK collection / atomic / I/O methods.
    if (owner.starts_with("java/util/concurrent/atomic/")
        && matches!(
            name,
            "set"
                | "setPlain"
                | "setOpaque"
                | "setVolatile"
                | "setRelease"
                | "lazySet"
                | "getAndSet"
                | "compareAndSet"
                | "compareAndExchange"
                | "compareAndExchangeAcquire"
                | "compareAndExchangeRelease"
                | "weakCompareAndSet"
                | "weakCompareAndSetPlain"
                | "weakCompareAndSetAcquire"
                | "weakCompareAndSetRelease"
                | "weakCompareAndSetVolatile"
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
                | "attemptMark"
                | "add"
                | "increment"
                | "decrement"
                | "reset"
                | "sumThenReset"
                | "accumulate"
                | "getThenReset"
        ))
        || (is_varhandle_owner
            && (name.starts_with("set")
                || name.starts_with("compareAnd")
                || name.starts_with("weakCompareAnd")
                || name.starts_with("getAnd")))
        || (is_unsafe_owner
            && (name.starts_with("put")
                || name.starts_with("compareAnd")
                || name.starts_with("getAnd")))
        || (owner == "java/lang/Thread" && name == "startVirtualThread")
        || (owner.starts_with("java/lang/Thread$Builder") && name == "start")
        || (is_executor_owner
            && matches!(
                name,
                "execute" | "submit" | "invokeAll" | "invokeAny" | "shutdown" | "shutdownNow"
            ))
        || (is_structured_task_scope && matches!(name, "fork" | "join" | "shutdown" | "close"))
        || ((owner.starts_with("java/util/")
            || hierarchy.is_subclass_of(owner, "java/util/Collection")
            || hierarchy.is_subclass_of(owner, "java/util/Map"))
            && matches!(
                name,
                "add"
                    | "addAll"
                    | "remove"
                    | "removeAll"
                    | "retainAll"
                    | "clear"
                    | "set"
                    | "put"
                    | "putAll"
                    | "putIfAbsent"
                    | "compute"
                    | "computeIfAbsent"
                    | "computeIfPresent"
                    | "merge"
                    | "replace"
                    | "replaceAll"
                    | "offer"
                    | "poll"
                    | "take"
                    | "push"
                    | "pop"
                    | "drainTo"
                    | "sort"
                    | "reverse"
                    | "shuffle"
                    | "swap"
                    | "fill"
            ))
        || (owner == "java/lang/System" && name == "arraycopy")
        || (owner == "java/lang/ThreadLocal" && matches!(name, "set" | "remove"))
        || ((owner.starts_with("java/io/PrintStream")
            || owner.starts_with("java/io/OutputStream")
            || owner.starts_with("java/io/Writer"))
            && (name.starts_with("print") || name.starts_with("write") || name == "append"))
        || (owner == "java/nio/file/Files"
            && (name.starts_with("write")
                || name.starts_with("create")
                || name.starts_with("delete")
                || matches!(name, "copy" | "move")))
        || (owner == "java/util/Objects" && !is_pure_objects_method(name, desc))
    {
        flags |= FLAG_WRITES_SHARED;
    }

    // Strict method+descriptor pure JDK whitelist (no class-wide wildcards).
    let is_pure_jdk = is_strict_pure_jdk_method(owner, name, desc);

    if !is_pure_jdk && (flags & FLAG_HAS_ENV_OR_CLOCK) == 0 {
        if !(is_varhandle_owner && name.ends_with("Fence")) {
            flags |= FLAG_READS_SHARED;
        }
    }

    ExternalCallClassification {
        flags,
        args_safe: is_pure_jdk,
        must_sync,
    }
}

fn is_pure_math_method(name: &str, desc: &str) -> bool {
    matches!(
        (name, desc),
        ("abs", "(I)I" | "(J)J" | "(F)F" | "(D)D")
            | ("absExact", "(I)I" | "(J)J")
            | ("min", "(II)I" | "(JJ)J" | "(FF)F" | "(DD)D")
            | ("max", "(II)I" | "(JJ)J" | "(FF)F" | "(DD)D")
            | ("addExact", "(II)I" | "(JJ)J")
            | ("subtractExact", "(II)I" | "(JJ)J")
            | ("multiplyExact", "(II)I" | "(JI)J" | "(JJ)J")
            | ("divideExact", "(II)I" | "(JJ)J")
            | ("floorDiv", "(II)I" | "(JI)J" | "(JJ)J")
            | ("floorDivExact", "(II)I" | "(JJ)J")
            | ("ceilDiv", "(II)I" | "(JI)J" | "(JJ)J")
            | ("ceilDivExact", "(II)I" | "(JJ)J")
            | ("floorMod", "(II)I" | "(JI)I" | "(JJ)J")
            | ("ceilMod", "(II)I" | "(JI)I" | "(JJ)J")
            | ("incrementExact", "(I)I" | "(J)J")
            | ("decrementExact", "(I)I" | "(J)J")
            | ("negateExact", "(I)I" | "(J)J")
            | ("toIntExact", "(J)I")
            | ("multiplyFull", "(II)J")
            | ("multiplyHigh", "(JJ)J")
            | ("unsignedMultiplyHigh", "(JJ)J")
            | ("round", "(F)I" | "(D)J")
            | ("getExponent", "(F)I" | "(D)I")
            | ("scalb", "(DI)D" | "(FI)F")
            | ("copySign", "(DD)D" | "(FF)F")
            | ("nextAfter", "(DD)D" | "(FD)F" | "(FF)F")
            | ("clamp", "(JII)I" | "(JJJ)J" | "(DDD)D" | "(FFF)F")
            | ("fma", "(DDD)D" | "(FFF)F")
            | ("atan2", "(DD)D")
            | ("IEEEremainder", "(DD)D")
            | ("pow", "(DD)D")
            | ("hypot", "(DD)D")
            | (
                "sin"
                    | "cos"
                    | "tan"
                    | "asin"
                    | "acos"
                    | "atan"
                    | "toRadians"
                    | "toDegrees"
                    | "exp"
                    | "log"
                    | "log10"
                    | "sqrt"
                    | "cbrt"
                    | "ceil"
                    | "floor"
                    | "rint"
                    | "sinh"
                    | "cosh"
                    | "tanh"
                    | "expm1"
                    | "log1p"
                    | "ulp"
                    | "signum"
                    | "nextUp"
                    | "nextDown",
                "(D)D"
            )
            | ("ulp" | "signum" | "nextUp" | "nextDown", "(F)F")
    )
}

fn is_pure_wrapper_method(owner: &str, name: &str, desc: &str) -> bool {
    let (prim, box_desc) = match owner {
        "java/lang/Boolean" => ("Z", "Ljava/lang/Boolean;"),
        "java/lang/Byte" => ("B", "Ljava/lang/Byte;"),
        "java/lang/Short" => ("S", "Ljava/lang/Short;"),
        "java/lang/Character" => ("C", "Ljava/lang/Character;"),
        "java/lang/Integer" => ("I", "Ljava/lang/Integer;"),
        "java/lang/Long" => ("J", "Ljava/lang/Long;"),
        "java/lang/Float" => ("F", "Ljava/lang/Float;"),
        "java/lang/Double" => ("D", "Ljava/lang/Double;"),
        _ => return false,
    };
    if (name == "<init>" && desc == format!("({prim})V"))
        || (name == "valueOf"
            && (desc == format!("({prim}){box_desc}")
                || (owner != "java/lang/Character"
                    && desc == format!("(Ljava/lang/String;){box_desc}"))))
        || (name == "toString"
            && (desc == "()Ljava/lang/String;" || desc == format!("({prim})Ljava/lang/String;")))
        || (name == "hashCode" && (desc == "()I" || desc == format!("({prim})I")))
        || (name == "equals" && desc == "(Ljava/lang/Object;)Z")
        || (name == "compareTo" && desc == format!("({box_desc})I"))
        || (name == "compare" && desc == format!("({prim}{prim})I"))
    {
        return true;
    }
    if matches!(
        owner,
        "java/lang/Byte" | "java/lang/Short" | "java/lang/Integer" | "java/lang/Long"
            | "java/lang/Float" | "java/lang/Double"
    ) && matches!(
        (name, desc),
        ("byteValue", "()B")
            | ("shortValue", "()S")
            | ("intValue", "()I")
            | ("longValue", "()J")
            | ("floatValue", "()F")
            | ("doubleValue", "()D")
    ) {
        return true;
    }
    match owner {
        "java/lang/Boolean" => matches!(
            (name, desc),
            ("booleanValue", "()Z")
                | ("parseBoolean", "(Ljava/lang/String;)Z")
                | ("logicalAnd" | "logicalOr" | "logicalXor", "(ZZ)Z")
        ),
        "java/lang/Byte" => matches!(
            (name, desc),
            ("parseByte", "(Ljava/lang/String;)B" | "(Ljava/lang/String;I)B")
                | ("decode", "(Ljava/lang/String;)Ljava/lang/Byte;")
                | ("toUnsignedInt", "(B)I")
                | ("toUnsignedLong", "(B)J")
                | ("compareUnsigned", "(BB)I")
        ),
        "java/lang/Short" => matches!(
            (name, desc),
            ("parseShort", "(Ljava/lang/String;)S" | "(Ljava/lang/String;I)S")
                | ("decode", "(Ljava/lang/String;)Ljava/lang/Short;")
                | ("reverseBytes", "(S)S")
                | ("toUnsignedInt", "(S)I")
                | ("toUnsignedLong", "(S)J")
                | ("compareUnsigned", "(SS)I")
        ),
        "java/lang/Character" => matches!(
            (name, desc),
            ("charValue", "()C")
                | ("reverseBytes", "(C)C")
                | ("isDigit" | "isLetter" | "isLetterOrDigit" | "isWhitespace" | "isSpaceChar"
                    | "isUpperCase" | "isLowerCase" | "isTitleCase" | "isBmpCodePoint"
                    | "isValidCodePoint" | "isSupplementaryCodePoint", "(C)Z" | "(I)Z")
                | ("isHighSurrogate" | "isLowSurrogate", "(C)Z")
                | ("isSurrogatePair", "(CC)Z")
                | ("toCodePoint", "(CC)I")
                | ("highSurrogate" | "lowSurrogate", "(I)C")
                | ("toUpperCase" | "toLowerCase" | "toTitleCase", "(C)C" | "(I)I")
                | ("digit", "(CI)I" | "(II)I")
                | ("forDigit", "(II)C")
                | ("charCount", "(I)I")
        ),
        "java/lang/Integer" => matches!(
            (name, desc),
            ("parseInt" | "parseUnsignedInt", "(Ljava/lang/String;)I" | "(Ljava/lang/String;I)I")
                | ("valueOf", "(Ljava/lang/String;I)Ljava/lang/Integer;")
                | ("decode", "(Ljava/lang/String;)Ljava/lang/Integer;")
                | ("toHexString" | "toOctalString" | "toBinaryString" | "toUnsignedString", "(I)Ljava/lang/String;")
                | ("toString" | "toUnsignedString", "(II)Ljava/lang/String;")
                | ("toUnsignedLong", "(I)J")
                | ("compareUnsigned" | "divideUnsigned" | "remainderUnsigned" | "min" | "max" | "sum"
                    | "rotateLeft" | "rotateRight", "(II)I")
                | ("highestOneBit" | "lowestOneBit" | "numberOfLeadingZeros" | "numberOfTrailingZeros"
                    | "bitCount" | "reverse" | "reverseBytes" | "signum", "(I)I")
        ),
        "java/lang/Long" => matches!(
            (name, desc),
            ("parseLong" | "parseUnsignedLong", "(Ljava/lang/String;)J" | "(Ljava/lang/String;I)J")
                | ("valueOf", "(Ljava/lang/String;I)Ljava/lang/Long;")
                | ("decode", "(Ljava/lang/String;)Ljava/lang/Long;")
                | ("toHexString" | "toOctalString" | "toBinaryString" | "toUnsignedString", "(J)Ljava/lang/String;")
                | ("toString" | "toUnsignedString", "(JI)Ljava/lang/String;")
                | ("compareUnsigned", "(JJ)I")
                | ("divideUnsigned" | "remainderUnsigned" | "min" | "max" | "sum", "(JJ)J")
                | ("rotateLeft" | "rotateRight", "(JI)J")
                | ("numberOfLeadingZeros" | "numberOfTrailingZeros" | "bitCount" | "signum", "(J)I")
                | ("highestOneBit" | "lowestOneBit" | "reverse" | "reverseBytes", "(J)J")
        ),
        "java/lang/Float" => matches!(
            (name, desc),
            ("parseFloat", "(Ljava/lang/String;)F")
                | ("isNaN" | "isInfinite", "()Z" | "(F)Z")
                | ("isFinite", "(F)Z")
                | ("floatToIntBits" | "floatToRawIntBits", "(F)I")
                | ("intBitsToFloat", "(I)F")
                | ("min" | "max" | "sum", "(FF)F")
        ),
        "java/lang/Double" => matches!(
            (name, desc),
            ("parseDouble", "(Ljava/lang/String;)D")
                | ("isNaN" | "isInfinite", "()Z" | "(D)Z")
                | ("isFinite", "(D)Z")
                | ("doubleToLongBits" | "doubleToRawLongBits", "(D)J")
                | ("longBitsToDouble", "(J)D")
                | ("min" | "max" | "sum", "(DD)D")
        ),
        _ => false,
    }
}

fn is_pure_string_method(name: &str, desc: &str) -> bool {
    matches!(
        (name, desc),
        ("<init>", "()V" | "(Ljava/lang/String;)V")
            | ("length" | "hashCode", "()I")
            | ("isEmpty" | "isBlank", "()Z")
            | ("charAt", "(I)C")
            | ("codePointAt" | "codePointBefore", "(I)I")
            | ("codePointCount" | "offsetByCodePoints", "(II)I")
            | ("equals", "(Ljava/lang/Object;)Z")
            | ("equalsIgnoreCase" | "startsWith" | "endsWith" | "matches", "(Ljava/lang/String;)Z")
            | ("startsWith", "(Ljava/lang/String;I)Z")
            | ("compareTo" | "compareToIgnoreCase", "(Ljava/lang/String;)I")
            | ("regionMatches", "(ILjava/lang/String;II)Z" | "(ZILjava/lang/String;II)Z")
            | ("indexOf" | "lastIndexOf", "(I)I" | "(II)I" | "(Ljava/lang/String;)I" | "(Ljava/lang/String;I)I")
            | ("indexOf", "(III)I" | "(Ljava/lang/String;II)I")
            | ("substring", "(I)Ljava/lang/String;" | "(II)Ljava/lang/String;")
            | ("subSequence", "(II)Ljava/lang/CharSequence;")
            | ("concat" | "stripIndent" | "translateEscapes", "()Ljava/lang/String;")
            | ("concat", "(Ljava/lang/String;)Ljava/lang/String;")
            | ("trim" | "strip" | "stripLeading" | "stripTrailing" | "toString", "()Ljava/lang/String;")
            | ("repeat", "(I)Ljava/lang/String;")
            | ("indent", "(I)Ljava/lang/String;")
            | ("replace", "(CC)Ljava/lang/String;")
            | ("replaceAll" | "replaceFirst", "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;")
            | ("split", "(Ljava/lang/String;)[Ljava/lang/String;" | "(Ljava/lang/String;I)[Ljava/lang/String;")
            | ("toCharArray", "()[C")
            | (
                "valueOf",
                "(Z)Ljava/lang/String;"
                    | "(C)Ljava/lang/String;"
                    | "(I)Ljava/lang/String;"
                    | "(J)Ljava/lang/String;"
                    | "(F)Ljava/lang/String;"
                    | "(D)Ljava/lang/String;"
            )
    )
}

fn is_strict_pure_jdk_method(owner: &str, name: &str, desc: &str) -> bool {
    match owner {
        "java/lang/Object" => matches!(
            (name, desc),
            ("<init>", "()V") | ("getClass", "()Ljava/lang/Class;")
        ),
        "java/lang/Math" | "java/lang/StrictMath" => is_pure_math_method(name, desc),
        "java/util/Objects" => is_pure_objects_method(name, desc),
        "java/lang/String" => is_pure_string_method(name, desc),
        "java/lang/Number" | "java/lang/Record" => name == "<init>" && desc == "()V",
        "java/lang/Enum" => matches!(
            (name, desc),
            ("<init>", "(Ljava/lang/String;I)V")
                | ("name", "()Ljava/lang/String;")
                | ("ordinal", "()I")
        ),
        "java/lang/Throwable" => matches!(
            (name, desc),
            (
                "<init>",
                "()V"
                    | "(Ljava/lang/String;)V"
                    | "(Ljava/lang/String;Ljava/lang/Throwable;)V"
            )
        ),
        _ => is_pure_wrapper_method(owner, name, desc),
    }
}

fn is_string_builder_or_buffer(owner: &str) -> bool {
    matches!(owner, "java/lang/StringBuilder" | "java/lang/StringBuffer")
}

fn classify_string_builder_method(
    owner: &str,
    name: &str,
    desc: &str,
) -> StringBuilderMethodKind {
    let self_ret = if owner == "java/lang/StringBuffer" {
        "Ljava/lang/StringBuffer;"
    } else {
        "Ljava/lang/StringBuilder;"
    };
    match (name, desc) {
        ("<init>", "()V" | "(I)V" | "(Ljava/lang/String;)V") => StringBuilderMethodKind::PureCtor,
        ("<init>", "(Ljava/lang/CharSequence;)V") => StringBuilderMethodKind::CharSeqCtor,
        ("length" | "capacity", "()I")
        | ("isEmpty", "()Z")
        | ("charAt", "(I)C")
        | ("codePointAt" | "codePointBefore", "(I)I")
        | ("codePointCount" | "offsetByCodePoints", "(II)I")
        | ("substring", "(I)Ljava/lang/String;" | "(II)Ljava/lang/String;")
        | ("subSequence", "(II)Ljava/lang/CharSequence;")
        | ("toString", "()Ljava/lang/String;")
        | ("indexOf" | "lastIndexOf", "(Ljava/lang/String;)I" | "(Ljava/lang/String;I)I") => {
            StringBuilderMethodKind::PureReader
        }
        ("compareTo", d) if d == format!("(L{owner};)I") => {
            StringBuilderMethodKind::CompareOtherBuilder
        }
        ("append", d) => {
            if d == format!("(Ljava/lang/Object;){self_ret}") {
                StringBuilderMethodKind::MutatorObjectArg(0)
            } else if d == format!("(Ljava/lang/CharSequence;){self_ret}")
                || d == format!("(Ljava/lang/CharSequence;II){self_ret}")
            {
                StringBuilderMethodKind::MutatorCharSeqArg(0)
            } else if d == format!("(Ljava/lang/StringBuffer;){self_ret}") {
                StringBuilderMethodKind::UnknownOrUnsafe
            } else if matches!(
                d.strip_suffix(self_ret),
                Some("(Z)" | "(C)" | "(I)" | "(J)" | "(F)" | "(D)" | "(Ljava/lang/String;)")
            ) {
                StringBuilderMethodKind::MutatorSafeArgs
            } else {
                StringBuilderMethodKind::UnknownOrUnsafe
            }
        }
        ("insert", d) => {
            if d == format!("(ILjava/lang/Object;){self_ret}") {
                StringBuilderMethodKind::MutatorObjectArg(1)
            } else if d == format!("(ILjava/lang/CharSequence;){self_ret}")
                || d == format!("(ILjava/lang/CharSequence;II){self_ret}")
            {
                StringBuilderMethodKind::MutatorCharSeqArg(1)
            } else if matches!(
                d.strip_suffix(self_ret),
                Some("(IZ)" | "(IC)" | "(II)" | "(IJ)" | "(IF)" | "(ID)" | "(ILjava/lang/String;)")
            ) {
                StringBuilderMethodKind::MutatorSafeArgs
            } else {
                StringBuilderMethodKind::UnknownOrUnsafe
            }
        }
        ("appendCodePoint", d) if d == format!("(I){self_ret}") => {
            StringBuilderMethodKind::MutatorSafeArgs
        }
        ("delete", d) if d == format!("(II){self_ret}") => {
            StringBuilderMethodKind::MutatorSafeArgs
        }
        ("deleteCharAt", d) if d == format!("(I){self_ret}") => {
            StringBuilderMethodKind::MutatorSafeArgs
        }
        ("replace", d) if d == format!("(IILjava/lang/String;){self_ret}") => {
            StringBuilderMethodKind::MutatorSafeArgs
        }
        ("reverse", d) if d == format!("(){self_ret}") => StringBuilderMethodKind::MutatorSafeArgs,
        ("setCharAt", "(IC)V")
        | ("setLength" | "ensureCapacity", "(I)V")
        | ("trimToSize", "()V") => StringBuilderMethodKind::MutatorSafeArgs,
        _ => StringBuilderMethodKind::UnknownOrUnsafe,
    }
}

fn is_pure_objects_method(name: &str, desc: &str) -> bool {
    matches!(
        (name, desc),
        ("isNull" | "nonNull", "(Ljava/lang/Object;)Z")
            | (
                "requireNonNull",
                "(Ljava/lang/Object;)Ljava/lang/Object;"
                    | "(Ljava/lang/Object;Ljava/lang/String;)Ljava/lang/Object;"
            )
            | ("requireNonNullElse", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;")
            | ("checkIndex", "(II)I" | "(JJ)J")
            | ("checkFromToIndex", "(III)I" | "(JJJ)J")
            | ("checkFromIndexSize", "(III)I" | "(JJJ)J")
            | ("toIdentityString", "(Ljava/lang/Object;)Ljava/lang/String;")
            | ("<init>", "()V")
    )
}

fn objects_callback_kind(owner: &str, name: &str, desc: &str) -> Option<ObjectsCallbackKind> {
    if owner == "java/lang/String"
        && name == "valueOf"
        && desc == "(Ljava/lang/Object;)Ljava/lang/String;"
    {
        return Some(ObjectsCallbackKind::ToString);
    }
    if owner != "java/util/Objects" {
        return None;
    }
    match (name, desc) {
        ("hashCode", "(Ljava/lang/Object;)I") => Some(ObjectsCallbackKind::HashCode),
        ("hash", "([Ljava/lang/Object;)I") => Some(ObjectsCallbackKind::HashVarargs),
        ("equals", "(Ljava/lang/Object;Ljava/lang/Object;)Z") => Some(ObjectsCallbackKind::Equals),
        ("deepEquals", "(Ljava/lang/Object;Ljava/lang/Object;)Z") => {
            Some(ObjectsCallbackKind::DeepEquals)
        }
        ("toString", "(Ljava/lang/Object;)Ljava/lang/String;")
        | ("toString", "(Ljava/lang/Object;Ljava/lang/String;)Ljava/lang/String;") => {
            Some(ObjectsCallbackKind::ToString)
        }
        _ => None,
    }
}

fn initial_frame_state(
    method: &MethodView<'_>,
    class_name: &str,
    hierarchy: &ClassHierarchy,
    max_locals: usize,
) -> FrameState {
    let param_types = parse_descriptor_param_types(method.descriptor.as_ref());
    let is_static = (method.access_flags & ACC_STATIC) != 0;
    let mut locals = vec![AVal::non_fresh(); max_locals.max(param_types.len() * 2 + 2)];

    let mut slot = 0usize;
    if !is_static {
        locals[0] = AVal {
            is_this: true,
            ty: AType::from_internal_name(class_name, hierarchy),
            class_const: ConstStrSet::Unknown,
            string_const: ConstStrSet::Unknown,
            reflected_field_owner: ConstStrSet::Unknown,
            reflected_field_name: ConstStrSet::Unknown,
            ..AVal::default()
        };
        slot = 1;
    }
    for (idx, pty) in param_types.iter().enumerate() {
        if slot >= locals.len() {
            locals.resize_with(slot + 2, AVal::non_fresh);
        }
        let mut val = AVal::non_fresh();
        if idx < 64 && is_ref_type_desc(pty) {
            val.param_bits = 1u64 << idx;
            val.ty = AType::from_descriptor(pty, hierarchy);
        }
        locals[slot] = val;
        slot += if is_two_slot_type(pty) { 2 } else { 1 };
    }

    FrameState {
        stack: Vec::new(),
        locals,
    }
}

fn decode_branch_targets(instr: &Instruction, bci_to_idx: &BTreeMap<u32, usize>) -> Vec<(u32, usize)> {
    let mut targets = Vec::new();
    let mut push_offset = |offset: i32| {
        let target_i64 = i64::from(instr.bci) + i64::from(offset);
        if target_i64 >= 0 {
            if let Ok(target_bci) = u32::try_from(target_i64) {
                if let Some(&idx) = bci_to_idx.get(&target_bci) {
                    targets.push((target_bci, idx));
                }
            }
        }
    };

    match &instr.operand {
        Operand::Branch(offset) => push_offset(*offset),
        Operand::TableSwitch {
            default_offset,
            offsets,
            ..
        } => {
            push_offset(*default_offset);
            for off in offsets {
                push_offset(*off);
            }
        }
        Operand::LookupSwitch {
            default_offset,
            pairs,
        } => {
            push_offset(*default_offset);
            for &(_, off) in pairs {
                push_offset(off);
            }
        }
        _ => {}
    }

    targets
}

fn resolve_object_method_component(
    hierarchy: &ClassHierarchy,
    method_index: &BTreeMap<MethodId, usize>,
    concrete_methods: &BTreeSet<MethodId>,
    native_method_indices: &BTreeSet<usize>,
    cha_cache: &mut ChaTargetCache,
    comp_cls: &str,
    m_name: &str,
    m_desc: &str,
    target_set: &mut BTreeSet<usize>,
) -> bool {
    let (targets, exceeded, _) = resolve_virtual_cached(
        hierarchy,
        method_index,
        concrete_methods,
        cha_cache,
        comp_cls,
        m_name,
        m_desc,
    );
    let has_native_target = targets.iter().any(|t| native_method_indices.contains(t));
    let mut is_external = exceeded
        || has_native_target
        || (targets.is_empty() && !inherits_only_object_method(hierarchy, comp_cls));
    target_set.extend(targets);

    if m_name == "toString" {
        let inherits_object_to_string = std::iter::once(comp_cls.to_owned())
            .chain(hierarchy.all_subtypes(comp_cls))
            .any(|ty| {
                if hierarchy.interface_classes.contains(&ty) {
                    return false;
                }
                let resolved = hierarchy.lookup_method_on_type(
                    &ty,
                    "toString",
                    "()Ljava/lang/String;",
                    concrete_methods,
                );
                resolved.is_empty()
                    || resolved.iter().any(|m| m.class_name == "java/lang/Object")
            });
        if inherits_object_to_string {
            let (hc_targets, hc_exceeded, _) = resolve_virtual_cached(
                hierarchy,
                method_index,
                concrete_methods,
                cha_cache,
                comp_cls,
                "hashCode",
                "()I",
            );
            let hc_native = hc_targets.iter().any(|t| native_method_indices.contains(t));
            if hc_exceeded
                || hc_native
                || (hc_targets.is_empty() && !inherits_only_object_method(hierarchy, comp_cls))
            {
                is_external = true;
            }
            target_set.extend(hc_targets);
        }
    }
    is_external
}

#[allow(clippy::too_many_arguments)]
fn resolve_objects_callback_class(
    hierarchy: &ClassHierarchy,
    method_index: &BTreeMap<MethodId, usize>,
    concrete_methods: &BTreeSet<MethodId>,
    native_method_indices: &BTreeSet<usize>,
    cha_cache: &mut ChaTargetCache,
    cls: &str,
    exact: bool,
    m_name: &str,
    m_desc: &str,
    target_set: &mut BTreeSet<usize>,
) -> bool {
    if cls.starts_with('[') || is_known_final_pure_jdk_value_type(cls) {
        return false;
    }
    if cls == "java/lang/Object" {
        return !exact;
    }
    if is_open_world_owner(cls) || !hierarchy.super_of.contains_key(cls) {
        return true;
    }
    if exact {
        let resolved = hierarchy.lookup_method_on_type(cls, m_name, m_desc, concrete_methods);
        if resolved.is_empty() {
            if !superclass_reaches_object_cleanly(hierarchy, cls) {
                return true;
            }
            if m_name == "toString" {
                return resolve_objects_callback_class(
                    hierarchy,
                    method_index,
                    concrete_methods,
                    native_method_indices,
                    cha_cache,
                    cls,
                    true,
                    "hashCode",
                    "()I",
                    target_set,
                );
            }
            return false;
        }
        let mut incomplete = false;
        let mut inherits_object_ts = false;
        for mid in resolved {
            if mid.class_name == "java/lang/Object" {
                inherits_object_ts = true;
                continue;
            }
            match method_index.get(&mid) {
                Some(&t_idx) => {
                    if native_method_indices.contains(&t_idx) {
                        incomplete = true;
                    }
                    target_set.insert(t_idx);
                }
                None => incomplete = true,
            }
        }
        if m_name == "toString" && inherits_object_ts {
            incomplete |= resolve_objects_callback_class(
                hierarchy,
                method_index,
                concrete_methods,
                native_method_indices,
                cha_cache,
                cls,
                true,
                "hashCode",
                "()I",
                target_set,
            );
        }
        return incomplete;
    }

    let mut is_external = resolve_object_method_component(
        hierarchy,
        method_index,
        concrete_methods,
        native_method_indices,
        cha_cache,
        cls,
        m_name,
        m_desc,
        target_set,
    );
    if !is_external {
        for ty in std::iter::once(cls.to_owned()).chain(hierarchy.all_subtypes(cls)) {
            if hierarchy.interface_classes.contains(&ty) {
                continue;
            }
            if hierarchy
                .lookup_method_on_type(&ty, m_name, m_desc, concrete_methods)
                .is_empty()
                && !inherits_only_object_method(hierarchy, &ty)
            {
                is_external = true;
                break;
            }
        }
    }
    is_external
}

#[allow(clippy::too_many_arguments)]
fn resolve_fill_in_stack_trace_callback_class(
    hierarchy: &ClassHierarchy,
    method_index: &BTreeMap<MethodId, usize>,
    concrete_methods: &BTreeSet<MethodId>,
    native_method_indices: &BTreeSet<usize>,
    cha_cache: &mut ChaTargetCache,
    cls: &str,
    exact: bool,
    target_set: &mut BTreeSet<usize>,
) -> bool {
    const FIST_NAME: &str = "fillInStackTrace";
    const FIST_DESC: &str = "()Ljava/lang/Throwable;";

    if is_known_throwable_root(cls) && !hierarchy.super_of.contains_key(cls) {
        return !exact;
    }
    if is_open_world_owner(cls) || !hierarchy.super_of.contains_key(cls) {
        return true;
    }
    if exact {
        let resolved =
            hierarchy.lookup_method_on_type(cls, FIST_NAME, FIST_DESC, concrete_methods);
        if resolved.is_empty() {
            return !superclass_reaches_throwable_cleanly(hierarchy, cls);
        }
        let mut incomplete = false;
        for mid in resolved {
            match method_index.get(&mid) {
                Some(&t_idx) => {
                    if native_method_indices.contains(&t_idx) {
                        incomplete = true;
                    }
                    target_set.insert(t_idx);
                }
                None => incomplete = true,
            }
        }
        return incomplete;
    }

    let (targets, exceeded, _) = resolve_virtual_cached(
        hierarchy,
        method_index,
        concrete_methods,
        cha_cache,
        cls,
        FIST_NAME,
        FIST_DESC,
    );
    let has_native_target = targets.iter().any(|t| native_method_indices.contains(t));
    let mut is_external = exceeded
        || has_native_target
        || (targets.is_empty() && !inherits_only_throwable_fill_in_stack_trace(hierarchy, cls));
    target_set.extend(targets);
    if !is_external {
        for ty in std::iter::once(cls.to_owned()).chain(hierarchy.all_subtypes(cls)) {
            if hierarchy.interface_classes.contains(&ty) {
                continue;
            }
            if hierarchy
                .lookup_method_on_type(&ty, FIST_NAME, FIST_DESC, concrete_methods)
                .is_empty()
                && !inherits_only_throwable_fill_in_stack_trace(hierarchy, &ty)
            {
                is_external = true;
                break;
            }
        }
    }
    is_external
}

#[allow(clippy::too_many_arguments)]
fn resolve_fill_in_stack_trace_callback_type(
    hierarchy: &ClassHierarchy,
    method_index: &BTreeMap<MethodId, usize>,
    concrete_methods: &BTreeSet<MethodId>,
    native_method_indices: &BTreeSet<usize>,
    cha_cache: &mut ChaTargetCache,
    ty: &AType,
    target_set: &mut BTreeSet<usize>,
) -> bool {
    let mut check_one = |cls: &str, exact: bool| -> bool {
        resolve_fill_in_stack_trace_callback_class(
            hierarchy,
            method_index,
            concrete_methods,
            native_method_indices,
            cha_cache,
            cls,
            exact,
            target_set,
        )
    };
    match ty {
        AType::Null => false,
        AType::Unset | AType::Unknown => true,
        AType::Class { name, exact } => check_one(name, *exact),
        AType::Union(items) => {
            let mut incomplete = false;
            for (name, exact) in items {
                incomplete |= check_one(name, *exact);
            }
            incomplete
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_objects_callback_type(
    hierarchy: &ClassHierarchy,
    method_index: &BTreeMap<MethodId, usize>,
    concrete_methods: &BTreeSet<MethodId>,
    native_method_indices: &BTreeSet<usize>,
    cha_cache: &mut ChaTargetCache,
    ty: &AType,
    m_name: &str,
    m_desc: &str,
    is_deep_equals: bool,
    target_set: &mut BTreeSet<usize>,
) -> bool {
    let mut check_one = |cls: &str, exact: bool| -> bool {
        if is_deep_equals && cls.starts_with('[') {
            return !is_exact_array_descriptor(cls);
        }
        resolve_objects_callback_class(
            hierarchy,
            method_index,
            concrete_methods,
            native_method_indices,
            cha_cache,
            cls,
            exact,
            m_name,
            m_desc,
            target_set,
        )
    };
    match ty {
        AType::Null => false,
        AType::Unset | AType::Unknown => true,
        AType::Class { name, exact } => check_one(name, *exact),
        AType::Union(items) => {
            let mut incomplete = false;
            for (name, exact) in items {
                incomplete |= check_one(name, *exact);
            }
            incomplete
        }
    }
}

fn simulate_method_body(
    cv: &ClassView<'_>,
    method: &MethodView<'_>,
    instrs: &[Instruction],
    max_locals: usize,
    hierarchy: &ClassHierarchy,
    declared_fields: &BTreeMap<FieldId, u16>,
    ef_fields: &BTreeMap<FieldId, u8>,
    method_index: &BTreeMap<MethodId, usize>,
    concrete_methods: &BTreeSet<MethodId>,
    native_method_indices: &BTreeSet<usize>,
    cha_cache: &mut ChaTargetCache,
    varhandle_ineligibility: &mut VarHandleIneligibility,
    ineligible_all_fields_classes: &mut BTreeSet<String>,
) -> Result<MethodAnalysisIR> {
    let class_name = cv.this_class.as_ref().to_owned();
    let method_name = method.name.as_ref().to_owned();
    let descriptor = method.descriptor.as_ref().to_owned();
    let id = MethodId {
        class_name: class_name.clone(),
        method_name: method_name.clone(),
        descriptor: descriptor.clone(),
    };

    let is_abstract = (method.access_flags & ACC_ABSTRACT) != 0;
    let is_static_method = (method.access_flags & ACC_STATIC) != 0;
    let is_overridable = (method.access_flags & (ACC_STATIC | ACC_PRIVATE | ACC_FINAL)) == 0
        && method_name != "<init>"
        && method_name != "<clinit>"
        && !hierarchy.effectively_final_classes.contains(&class_name);

    let mut local_flags = 0u16;
    let is_native = (method.access_flags & ACC_NATIVE) != 0;
    let is_synchronized = (method.access_flags & ACC_SYNCHRONIZED) != 0 && !is_native && !is_abstract;
    if (method.access_flags & ACC_SYNCHRONIZED) != 0 {
        local_flags |= FLAG_HAS_SYNC;
    }
    if is_native {
        local_flags |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
    }
    if hierarchy.effectively_final_classes.contains(&class_name) {
        local_flags |= FLAG_IS_EFFECTIVELY_FINAL_CLASS;
    }

    let returns_ref = is_ref_return_type(&descriptor);

    if is_native || instrs.is_empty() {
        let mut local_arg_escape_bits = 0u64;
        let mut local_arg_escape_mask = 0u16;
        let mut local_this_escapes = false;
        let mut has_areturn = false;
        let mut returns_non_fresh = false;
        let mut local_returned_param_bits = 0u64;
        let mut local_returns_this = false;

        if is_native {
            let param_types = parse_descriptor_param_types(&descriptor);
            for (idx, pty) in param_types.iter().enumerate() {
                if idx < 64 && is_ref_type_desc(pty) {
                    local_arg_escape_bits |= 1u64 << idx;
                }
            }
            let param_count = param_types.len().min(8);
            let mask_limit = if param_count == 8 {
                0xFFu8
            } else {
                (1u8 << param_count) - 1
            };
            local_arg_escape_mask = u16::from((local_arg_escape_bits as u8) & mask_limit) << 6;
            local_this_escapes = !is_static_method;
            if returns_ref {
                has_areturn = true;
                returns_non_fresh = true;
                local_returned_param_bits = local_arg_escape_bits;
                local_returns_this = !is_static_method;
            }
        }

        return Ok(MethodAnalysisIR {
            id,
            local_flags,
            local_this_escapes,
            local_arg_escape_mask,
            local_arg_escape_bits,
            local_escaped_alloc_ids: 0,
            local_escaped_call_sites: BTreeSet::new(),
            returns_ref,
            has_areturn,
            returns_non_fresh,
            returned_alloc_ids: 0,
            local_returned_param_bits,
            local_returns_this,
            return_call_sites: BTreeSet::new(),
            call_sites: Vec::new(),
            all_callees: Vec::new(),
            has_non_field_reads_shared: is_native,
            has_non_field_writes_shared: is_native,
            fresh_array_write_allocs: 0,
            fresh_array_read_allocs: 0,
            fresh_builder_mutated_allocs: 0,
            fresh_builder_read_allocs: 0,
            fresh_string_buffer_sync_allocs: 0,
            fresh_array_aastores: Vec::new(),
            field_reads: Vec::new(),
            field_writes: Vec::new(),
            init_this_putfields: BTreeSet::new(),
            init_non_this_putfields: BTreeSet::new(),
            backward_edges: Vec::new(),
            cfg_normal_succs: Vec::new(),
            cfg_exc_succs: Vec::new(),
            instr_has_local_sync: Vec::new(),
            instr_can_call_must_sync: Vec::new(),
            instr_can_call_exc_must_sync: Vec::new(),
            instr_may_exit_exc_uncaught: Vec::new(),
            instr_is_normal_return: Vec::new(),
            instr_callees: Vec::new(),
            is_synchronized,
            is_native,
            is_abstract,
            is_overridable,
        });
    }

    let mut bci_to_idx = BTreeMap::new();
    for (idx, instr) in instrs.iter().enumerate() {
        bci_to_idx.insert(instr.bci, idx);
    }

    let exception_table = method
        .code
        .as_ref()
        .map(|c| c.exception_table.as_slice())
        .unwrap_or(&[]);

    // Track instruction-level metadata indexed by `instr_idx` so multi-visit dataflow merges cleanly.
    let mut local_this_escapes = false;
    let mut local_arg_escape_bits = 0u64;
    let mut local_escaped_alloc_ids = 0u64;
    let mut local_escaped_call_sites = BTreeSet::new();
    let mut has_areturn = false;
    let mut returns_non_fresh = false;
    let mut returned_alloc_ids = 0u64;
    let mut local_returned_param_bits = 0u64;
    let mut local_returns_this = false;
    let mut return_call_sites = BTreeSet::new();
    let mut call_sites_by_instr: BTreeMap<usize, usize> = BTreeMap::new();
    let mut builder_cb_sites: BTreeMap<usize, usize> = BTreeMap::new();
    let mut cause_to_string_cb_sites: BTreeMap<usize, usize> = BTreeMap::new();
    let mut fill_in_stack_trace_cb_sites: BTreeMap<usize, usize> = BTreeMap::new();
    let mut string_concat_cb_sites: BTreeMap<usize, Vec<(usize, usize)>> = BTreeMap::new();
    let mut call_site_instr_idx: Vec<usize> = Vec::new();
    let mut indy_kinds: BTreeMap<usize, IndyKind> = BTreeMap::new();
    let mut call_sites: Vec<CallArgFlow> = Vec::new();
    let mut all_callees_set = BTreeSet::new();
    let mut instr_has_local_sync = vec![false; instrs.len()];
    let mut instr_can_call_must_sync = vec![false; instrs.len()];
    let mut instr_can_call_exc_must_sync = vec![false; instrs.len()];
    let mut instr_is_normal_return = vec![false; instrs.len()];
    let mut instr_callees: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); instrs.len()];
    let already_initialized = already_initialized_classes(&class_name, hierarchy);

    let apply_ext_flags = |ext: ExternalCallClassification,
                           resolved_empty: bool,
                           fanout_exceeded: bool,
                           has_native_target: bool,
                           is_static_invoke: bool,
                           idx: usize,
                           local_flags: &mut u16,
                           has_non_field_reads_shared: &mut bool,
                           has_non_field_writes_shared: &mut bool,
                           instr_has_local_sync: &mut [bool],
                           instr_can_call_must_sync: &mut [bool],
                           instr_can_call_exc_must_sync: &mut [bool]|
     -> bool {
        *local_flags |= ext.flags;
        if (ext.flags & FLAG_READS_SHARED) != 0 {
            *has_non_field_reads_shared = true;
        }
        if (ext.flags & FLAG_WRITES_SHARED) != 0 {
            *has_non_field_writes_shared = true;
        }
        if ext.must_sync && !fanout_exceeded && !has_native_target {
            if resolved_empty {
                instr_has_local_sync[idx] = true;
            } else {
                instr_can_call_must_sync[idx] = true;
                if is_static_invoke {
                    instr_can_call_exc_must_sync[idx] = true;
                }
            }
        }
        ext.args_safe && !fanout_exceeded && !has_native_target
    };

    let mut has_non_field_reads_shared = is_native;
    let mut has_non_field_writes_shared = is_native;
    let mut field_reads = Vec::new();
    let mut field_writes = Vec::new();
    let mut init_this_putfields = BTreeSet::new();
    let mut init_non_this_putfields = BTreeSet::new();

    let mut next_alloc_bit = 0usize;
    let mut alloc_bit_for = || -> Option<u64> {
        if next_alloc_bit < MAX_ALLOC_SITE_BITS {
            let bit = 1u64 << next_alloc_bit;
            next_alloc_bit += 1;
            Some(bit)
        } else {
            None
        }
    };
    let mut instr_alloc_bit: Vec<Option<u64>> = vec![None; instrs.len()];

    let mut ldc_classes: BTreeSet<String> = BTreeSet::new();
    let mut field_owners: BTreeSet<String> = BTreeSet::new();
    let mut has_varhandle_or_updater_call = false;
    let mut has_reflective_or_unsafe_write = false;

    // Pre-scan instruction-level field/sync/call/allocation properties once per instruction.
    for (idx, instr) in instrs.iter().enumerate() {
        match instr.opcode {
            OP_LDC | OP_LDC_W => {
                if let Operand::CpIndex(cp_idx) = instr.operand {
                    if let Ok(cls_name) = cv.cp.class_name(cp_idx) {
                        ldc_classes.insert(cls_name.into_owned());
                    }
                }
            }
            OP_IALOAD..=OP_SALOAD if instr.opcode != OP_AALOAD => {
                local_flags |= FLAG_READS_SHARED;
                has_non_field_reads_shared = true;
            }
            OP_IASTORE..=OP_SASTORE | OP_AALOAD => {
                // Reference loads and writes to non-escaping fresh local arrays are refined
                // during abstract stack simulation.
            }
            OP_IRETURN..=OP_RETURN => {
                instr_is_normal_return[idx] = true;
            }
            OP_MONITORENTER | OP_MONITOREXIT => {
                local_flags |= FLAG_HAS_SYNC;
                instr_has_local_sync[idx] = true;
            }
            OP_NEW | OP_NEWARRAY | OP_ANEWARRAY | OP_MULTIANEWARRAY => {
                instr_alloc_bit[idx] = alloc_bit_for();
                if instr.opcode == OP_NEW {
                    if let Operand::CpIndex(cp_idx) = instr.operand {
                        if let Ok(cls_name) = cv.cp.class_name(cp_idx) {
                            record_clinit_callees(
                                cls_name.as_ref(),
                                hierarchy,
                                method_index,
                                &already_initialized,
                                &mut all_callees_set,
                            );
                        }
                    }
                }
            }
            OP_GETSTATIC | OP_GETFIELD => {
                if let Operand::CpIndex(cp_idx) = instr.operand {
                    let mref = cv.cp.member_ref(cp_idx)?;
                    field_owners.insert(mref.owner.as_ref().to_owned());
                    let is_static_op = instr.opcode == OP_GETSTATIC;
                    let fid = resolve_declared_field(
                        hierarchy,
                        declared_fields,
                        mref.owner.as_ref(),
                        mref.name.as_ref(),
                        mref.descriptor.as_ref(),
                    );
                    if is_static_op {
                        record_clinit_callees(
                            &fid.owner,
                            hierarchy,
                            method_index,
                            &already_initialized,
                            &mut all_callees_set,
                        );
                    }
                    if !ef_fields.contains_key(&fid) {
                        local_flags |= FLAG_READS_SHARED;
                    }
                    field_reads.push(fid);
                }
            }
            OP_PUTSTATIC | OP_PUTFIELD => {
                if let Operand::CpIndex(cp_idx) = instr.operand {
                    let mref = cv.cp.member_ref(cp_idx)?;
                    field_owners.insert(mref.owner.as_ref().to_owned());
                    let is_static_op = instr.opcode == OP_PUTSTATIC;
                    let fid = resolve_declared_field(
                        hierarchy,
                        declared_fields,
                        mref.owner.as_ref(),
                        mref.name.as_ref(),
                        mref.descriptor.as_ref(),
                    );
                    if is_static_op {
                        record_clinit_callees(
                            &fid.owner,
                            hierarchy,
                            method_index,
                            &already_initialized,
                            &mut all_callees_set,
                        );
                    }
                    let is_safe_ef_write = match ef_fields.get(&fid) {
                        Some(&ef_flag) if (ef_flag & EF_STATIC_CLINIT_ONLY) != 0 => {
                            is_static_op && method_name == "<clinit>" && class_name == fid.owner
                        }
                        Some(&ef_flag)
                            if (ef_flag & EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED) != 0 =>
                        {
                            !is_static_op && method_name == "<init>" && class_name == fid.owner
                        }
                        _ => false,
                    };
                    if !is_safe_ef_write {
                        local_flags |= FLAG_WRITES_SHARED;
                    }
                    field_writes.push((fid, is_static_op));
                }
            }
            OP_INVOKEVIRTUAL | OP_INVOKESPECIAL | OP_INVOKESTATIC | OP_INVOKEINTERFACE => {
                let cp_idx = match instr.operand {
                    Operand::CpIndex(i) => i,
                    Operand::InvokeInterface { cp_index, .. } => cp_index,
                    _ => 0,
                };
                if cp_idx != 0 {
                    let mref = cv.cp.member_ref(cp_idx)?;
                    let owner = mref.owner.as_ref();
                    let name = mref.name.as_ref();
                    let desc = mref.descriptor.as_ref();

                    if owner == "java/lang/invoke/VarHandle"
                        || (owner.starts_with("java/util/concurrent/atomic/Atomic")
                            && owner.ends_with("FieldUpdater")
                            && name != "newUpdater")
                    {
                        has_varhandle_or_updater_call = true;
                        for pty in parse_descriptor_param_types(desc) {
                            if let Some(cls) = pty.strip_prefix('L').and_then(|s| s.strip_suffix(';')) {
                                if !is_open_world_owner(cls) && cls != "java/lang/Object" {
                                    varhandle_ineligibility
                                        .classes
                                        .extend(collect_ancestors_including_self(hierarchy, cls));
                                }
                            }
                        }
                    }

                    if (owner == "java/lang/reflect/Field" && name.starts_with("set"))
                        || (matches!(owner, "sun/misc/Unsafe" | "jdk/internal/misc/Unsafe")
                            && (name.starts_with("put")
                                || name.starts_with("compareAnd")
                                || name.starts_with("getAnd")))
                    {
                        has_reflective_or_unsafe_write = true;
                    }

                    let is_own_or_super_init = instr.opcode == OP_INVOKESPECIAL
                        && name == "<init>"
                        && (owner == class_name || cv.super_class.as_deref() == Some(owner));
                    let own_or_super_init_safe = is_own_or_super_init
                        && matches!(
                            owner,
                            "java/lang/Object" | "java/lang/Record" | "java/lang/Enum"
                        );

                    let mut resolved_targets = Vec::new();
                    let mut fanout_exceeded = false;
                    let mut has_external_candidate = false;
                    let obj_callback = if instr.opcode == OP_INVOKESTATIC {
                        objects_callback_kind(owner, name, desc)
                    } else {
                        None
                    };
                    let builder_kind =
                        if obj_callback.is_none() && is_string_builder_or_buffer(owner) {
                            Some(classify_string_builder_method(owner, name, desc))
                        } else {
                            None
                        };
                    let is_string_buffer_site =
                        builder_kind.is_some() && owner == "java/lang/StringBuffer";

                    if obj_callback.is_none() && builder_kind.is_none() {
                        if instr.opcode == OP_INVOKEVIRTUAL || instr.opcode == OP_INVOKEINTERFACE {
                            let (targets, exceeded, ext_candidate) = resolve_virtual_cached(
                                hierarchy,
                                method_index,
                                concrete_methods,
                                cha_cache,
                                owner,
                                name,
                                desc,
                            );
                            resolved_targets = targets;
                            fanout_exceeded = exceeded;
                            has_external_candidate = ext_candidate;
                        } else if let Some((target_idx, decl_cls)) =
                            resolve_static_or_special_method_with_owner(
                                hierarchy,
                                method_index,
                                owner,
                                name,
                                desc,
                            )
                        {
                            resolved_targets.push(target_idx);
                            if instr.opcode == OP_INVOKESTATIC {
                                record_clinit_callees(
                                    &decl_cls,
                                    hierarchy,
                                    method_index,
                                    &already_initialized,
                                    &mut all_callees_set,
                                );
                            }
                        } else if instr.opcode == OP_INVOKESPECIAL && name != "<init>" {
                            let (mids, ext_candidate) = hierarchy
                                .lookup_method_on_type_with_external(
                                    owner,
                                    name,
                                    desc,
                                    concrete_methods,
                                );
                            if ext_candidate {
                                has_external_candidate = true;
                            }
                            for mid in mids {
                                if let Some(&target_idx) = method_index.get(&mid) {
                                    resolved_targets.push(target_idx);
                                }
                            }
                        } else if instr.opcode == OP_INVOKESTATIC {
                            record_clinit_callees(
                                owner,
                                hierarchy,
                                method_index,
                                &already_initialized,
                                &mut all_callees_set,
                            );
                        }
                    } else if instr.opcode == OP_INVOKESTATIC {
                        // Static callbacks (`Objects.*`, `String.valueOf`) still trigger JVMS
                        // static initialization of their declaring class if ever defined in CP.
                        record_clinit_callees(
                            owner,
                            hierarchy,
                            method_index,
                            &already_initialized,
                            &mut all_callees_set,
                        );
                    }

                    let has_native_target = resolved_targets
                        .iter()
                        .any(|t| native_method_indices.contains(t));
                    let has_external_target = obj_callback.is_none()
                        && builder_kind.is_none()
                        && (resolved_targets.is_empty()
                            || is_open_world_owner(owner)
                            || fanout_exceeded
                            || has_native_target
                            || has_external_candidate);
                    let mut external_args_safe = false;
                    if fanout_exceeded || has_external_candidate {
                        local_flags |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
                        has_non_field_reads_shared = true;
                        has_non_field_writes_shared = true;
                    }
                    if has_external_target {
                        let ext = classify_external_call(hierarchy, owner, name, desc);
                        external_args_safe = apply_ext_flags(
                            ext,
                            resolved_targets.is_empty(),
                            fanout_exceeded || has_external_candidate,
                            has_native_target,
                            instr.opcode == OP_INVOKESTATIC,
                            idx,
                            &mut local_flags,
                            &mut has_non_field_reads_shared,
                            &mut has_non_field_writes_shared,
                            &mut instr_has_local_sync,
                            &mut instr_can_call_must_sync,
                            &mut instr_can_call_exc_must_sync,
                        );
                    } else if builder_kind.is_some() {
                        external_args_safe = true;
                    } else if obj_callback.is_none()
                        && !resolved_targets.is_empty()
                        && !fanout_exceeded
                        && !has_native_target
                        && !has_external_candidate
                    {
                        instr_can_call_must_sync[idx] = true;
                        if instr.opcode == OP_INVOKESTATIC {
                            instr_can_call_exc_must_sync[idx] = true;
                        }
                    }

                    let is_fluid_builder_ret = builder_kind.is_some()
                        && descriptor_return_type(desc) == format!("L{owner};");
                    if is_ref_return_type(desc) && !is_fluid_builder_ret {
                        instr_alloc_bit[idx] = alloc_bit_for();
                    }

                    for &t in &resolved_targets {
                        all_callees_set.insert(t);
                        instr_callees[idx].insert(t);
                    }

                    let arg_slots = if let Some(bk) = builder_kind {
                        match bk {
                            StringBuilderMethodKind::PureCtor
                            | StringBuilderMethodKind::PureReader
                            | StringBuilderMethodKind::MutatorSafeArgs
                            | StringBuilderMethodKind::MutatorObjectArg(_) => 0,
                            StringBuilderMethodKind::CharSeqCtor
                            | StringBuilderMethodKind::CompareOtherBuilder
                            | StringBuilderMethodKind::MutatorCharSeqArg(_)
                            | StringBuilderMethodKind::UnknownOrUnsafe => {
                                descriptor_param_count(desc).min(64)
                            }
                        }
                    } else {
                        match obj_callback {
                            Some(ObjectsCallbackKind::Equals | ObjectsCallbackKind::DeepEquals) => {
                                1
                            }
                            Some(
                                ObjectsCallbackKind::HashCode
                                | ObjectsCallbackKind::HashVarargs
                                | ObjectsCallbackKind::ToString
                                | ObjectsCallbackKind::FillInStackTrace,
                            ) => 0,
                            None => descriptor_param_count(desc).min(64),
                        }
                    };

                    let site_idx = call_sites.len();
                    call_sites_by_instr.insert(idx, site_idx);
                    call_site_instr_idx.push(idx);
                    call_sites.push(CallArgFlow {
                        site_idx,
                        owner: owner.to_owned(),
                        name: name.to_owned(),
                        desc: desc.to_owned(),
                        args: vec![ArgFlow::default(); arg_slots],
                        receiver_param_bits: 0,
                        receiver_has_this: false,
                        receiver_alloc_ids: 0,
                        receiver_call_sites: BTreeSet::new(),
                        return_alloc_bit: instr_alloc_bit[idx],
                        targets: resolved_targets,
                        has_external_target,
                        is_own_or_super_init,
                        own_or_super_init_safe,
                        external_args_safe,
                        is_object_method_indy: false,
                        objects_callback: obj_callback,
                        builder_kind,
                        is_string_buffer_site,
                    });
                    if builder_kind.and_then(|k| k.obj_arg_pos()).is_some()
                        || (instr.opcode == OP_INVOKESPECIAL
                            && name == "<init>"
                            && desc == "(Ljava/lang/Throwable;)V"
                            && call_sites[site_idx].targets.is_empty()
                            && is_known_throwable_root(owner))
                    {
                        let cb_site_idx = call_sites.len();
                        call_site_instr_idx.push(idx);
                        if builder_kind.is_some() {
                            builder_cb_sites.insert(idx, cb_site_idx);
                        } else {
                            cause_to_string_cb_sites.insert(idx, cb_site_idx);
                        }
                        call_sites.push(CallArgFlow {
                            site_idx: cb_site_idx,
                            owner: owner.to_owned(),
                            name: name.to_owned(),
                            desc: desc.to_owned(),
                            args: Vec::new(),
                            receiver_param_bits: 0,
                            receiver_has_this: false,
                            receiver_alloc_ids: 0,
                            receiver_call_sites: BTreeSet::new(),
                            return_alloc_bit: None,
                            targets: Vec::new(),
                            has_external_target: false,
                            is_own_or_super_init: false,
                            own_or_super_init_safe: false,
                            external_args_safe: true,
                            is_object_method_indy: false,
                            objects_callback: Some(ObjectsCallbackKind::ToString),
                            builder_kind: None,
                            is_string_buffer_site: false,
                        });
                    }
                    if instr.opcode == OP_INVOKESPECIAL
                        && name == "<init>"
                        && call_sites[site_idx].targets.is_empty()
                        && is_throwable_ctor_owner(hierarchy, owner)
                    {
                        let cb_site_idx = call_sites.len();
                        call_site_instr_idx.push(idx);
                        fill_in_stack_trace_cb_sites.insert(idx, cb_site_idx);
                        call_sites.push(CallArgFlow {
                            site_idx: cb_site_idx,
                            owner: owner.to_owned(),
                            name: name.to_owned(),
                            desc: desc.to_owned(),
                            args: Vec::new(),
                            receiver_param_bits: 0,
                            receiver_has_this: false,
                            receiver_alloc_ids: 0,
                            receiver_call_sites: BTreeSet::new(),
                            return_alloc_bit: None,
                            targets: Vec::new(),
                            has_external_target: false,
                            is_own_or_super_init: false,
                            own_or_super_init_safe: false,
                            external_args_safe: true,
                            is_object_method_indy: false,
                            objects_callback: Some(ObjectsCallbackKind::FillInStackTrace),
                            builder_kind: None,
                            is_string_buffer_site: false,
                        });
                    }
                }
            }
            OP_INVOKEDYNAMIC => {
                if let Operand::InvokeDynamic { cp_index } = instr.operand {
                    let indy = cv.cp.invoke_dynamic(cp_index)?;
                    let bsm_opt = cv
                        .bootstrap_methods
                        .get(indy.bootstrap_method_attr_index as usize);
                    let bsm_target = bsm_opt
                        .and_then(|bsm| cv.cp.method_handle(bsm.method_ref).ok())
                        .and_then(|mh| mh.target);
                    let bsm_owner = bsm_target.as_ref().map(|t| t.owner.as_ref().to_owned());
                    let bsm_name = bsm_target.as_ref().map(|t| t.name.as_ref().to_owned());

                    let mut resolved_targets = Vec::new();
                    let mut has_external_target = false;
                    let mut external_args_safe = false;
                    let mut is_object_method_indy = false;
                    let mut concat_cb_param_positions: Vec<usize> = Vec::new();

                    let kind = match bsm_owner.as_deref() {
                        Some("java/lang/invoke/StringConcatFactory") => {
                            if matches!(
                                bsm_name.as_deref(),
                                Some("makeConcat" | "makeConcatWithConstants")
                            ) {
                                concat_cb_param_positions =
                                    parse_descriptor_param_types(indy.descriptor.as_ref())
                                        .into_iter()
                                        .enumerate()
                                        .filter_map(|(p_idx, pty)| {
                                            (!is_pure_string_concat_param_desc(pty))
                                                .then_some(p_idx)
                                        })
                                        .collect();
                                external_args_safe = true;
                                IndyKind::PureBuiltIn
                            } else {
                                local_flags |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
                                has_non_field_reads_shared = true;
                                has_non_field_writes_shared = true;
                                has_external_target = true;
                                IndyKind::Unknown
                            }
                        }
                        Some("java/lang/runtime/ObjectMethods") => {
                            is_object_method_indy = true;
                            let target_sig = match indy.name.as_ref() {
                                "toString" => Some(("toString", "()Ljava/lang/String;", false)),
                                "equals" => Some(("equals", "(Ljava/lang/Object;)Z", true)),
                                "hashCode" => Some(("hashCode", "()I", false)),
                                _ => None,
                            };
                            if let Some((m_name, m_desc, is_equals)) = target_sig {
                                let mut component_descs: Vec<String> = if !cv.record_components.is_empty() {
                                    cv.record_components
                                        .iter()
                                        .map(|rc| rc.descriptor.as_ref().to_owned())
                                        .collect()
                                } else {
                                    cv.fields
                                        .iter()
                                        .filter(|f| (f.access_flags & ACC_STATIC) == 0)
                                        .map(|f| f.descriptor.as_ref().to_owned())
                                        .collect()
                                };
                                if component_descs.is_empty() {
                                    if let Some(bsm) = bsm_opt {
                                        for &arg_idx in bsm.arguments.iter().skip(2) {
                                            if let Ok(mh) = cv.cp.method_handle(arg_idx) {
                                                if let Some(t) = mh.target {
                                                    component_descs.push(t.descriptor.into_owned());
                                                }
                                            }
                                        }
                                    }
                                }
                                let mut target_set = BTreeSet::new();
                                for comp_desc in component_descs {
                                    if let Some(comp_cls) = comp_desc
                                        .strip_prefix('L')
                                        .and_then(|s| s.strip_suffix(';'))
                                    {
                                        if is_known_final_pure_jdk_value_type(comp_cls) {
                                            continue;
                                        }
                                        if comp_cls == "java/lang/Object"
                                            || is_open_world_owner(comp_cls)
                                            || !hierarchy.super_of.contains_key(comp_cls)
                                        {
                                            has_external_target = true;
                                            local_flags |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
                                            has_non_field_reads_shared = true;
                                            has_non_field_writes_shared = true;
                                            continue;
                                        }
                                        if resolve_object_method_component(
                                            hierarchy,
                                            method_index,
                                            concrete_methods,
                                            native_method_indices,
                                            cha_cache,
                                            comp_cls,
                                            m_name,
                                            m_desc,
                                            &mut target_set,
                                        ) {
                                            has_external_target = true;
                                            local_flags |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
                                            has_non_field_reads_shared = true;
                                            has_non_field_writes_shared = true;
                                        }
                                    }
                                }
                                resolved_targets = target_set.into_iter().collect();
                                IndyKind::ObjectMethod { is_equals }
                            } else {
                                local_flags |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
                                has_non_field_reads_shared = true;
                                has_non_field_writes_shared = true;
                                has_external_target = true;
                                IndyKind::Unknown
                            }
                        }
                        Some("java/lang/invoke/LambdaMetafactory") => {
                            if let Some(target) = cv.resolve_invokedynamic_target(cp_index) {
                                let is_instance_impl = matches!(target.impl_ref_kind, 5 | 7 | 9);
                                let mut fanout_exceeded = false;
                                let mut has_external_candidate = false;
                                if matches!(target.impl_ref_kind, 5 | 9) {
                                    let (targets, exceeded, ext_candidate) = resolve_virtual_cached(
                                        hierarchy,
                                        method_index,
                                        concrete_methods,
                                        cha_cache,
                                        &target.impl_owner,
                                        &target.impl_name,
                                        &target.impl_descriptor,
                                    );
                                    resolved_targets = targets;
                                    fanout_exceeded = exceeded;
                                    has_external_candidate = ext_candidate;
                                } else if let Some(target_idx) = resolve_static_or_special_method(
                                    hierarchy,
                                    method_index,
                                    &target.impl_owner,
                                    &target.impl_name,
                                    &target.impl_descriptor,
                                ) {
                                    resolved_targets.push(target_idx);
                                } else if target.impl_ref_kind == 7 && target.impl_name != "<init>"
                                {
                                    let (mids, ext_candidate) = hierarchy
                                        .lookup_method_on_type_with_external(
                                            &target.impl_owner,
                                            &target.impl_name,
                                            &target.impl_descriptor,
                                            concrete_methods,
                                        );
                                    if ext_candidate {
                                        has_external_candidate = true;
                                    }
                                    for mid in mids {
                                        if let Some(&target_idx) = method_index.get(&mid) {
                                            resolved_targets.push(target_idx);
                                        }
                                    }
                                }
                                let has_native_target = resolved_targets
                                    .iter()
                                    .any(|t| native_method_indices.contains(t));
                                has_external_target = resolved_targets.is_empty()
                                    || is_open_world_owner(&target.impl_owner)
                                    || fanout_exceeded
                                    || has_native_target
                                    || has_external_candidate;
                                if fanout_exceeded || has_external_candidate {
                                    local_flags |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
                                    has_non_field_reads_shared = true;
                                    has_non_field_writes_shared = true;
                                }
                                if has_external_target {
                                    let ext = classify_external_call(
                                        hierarchy,
                                        &target.impl_owner,
                                        &target.impl_name,
                                        &target.impl_descriptor,
                                    );
                                    external_args_safe = apply_ext_flags(
                                        ext,
                                        resolved_targets.is_empty(),
                                        fanout_exceeded || has_external_candidate,
                                        has_native_target,
                                        false,
                                        idx,
                                        &mut local_flags,
                                        &mut has_non_field_reads_shared,
                                        &mut has_non_field_writes_shared,
                                        &mut instr_has_local_sync,
                                        &mut instr_can_call_must_sync,
                                        &mut instr_can_call_exc_must_sync,
                                    );
                                } else if !resolved_targets.is_empty()
                                    && !fanout_exceeded
                                    && !has_native_target
                                    && !has_external_candidate
                                {
                                    instr_can_call_must_sync[idx] = true;
                                }
                                IndyKind::Lambda { is_instance_impl }
                            } else {
                                local_flags |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
                                has_non_field_reads_shared = true;
                                has_non_field_writes_shared = true;
                                has_external_target = true;
                                IndyKind::Unknown
                            }
                        }
                        _ => {
                            local_flags |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
                            has_non_field_reads_shared = true;
                            has_non_field_writes_shared = true;
                            has_external_target = true;
                            IndyKind::Unknown
                        }
                    };

                    for &t in &resolved_targets {
                        all_callees_set.insert(t);
                        instr_callees[idx].insert(t);
                    }

                    let indy_param_count = descriptor_param_count(indy.descriptor.as_ref());
                    let arg_slots = match kind {
                        IndyKind::ObjectMethod { is_equals } => usize::from(is_equals),
                        IndyKind::Lambda { is_instance_impl } => {
                            indy_param_count.saturating_sub(usize::from(is_instance_impl)).min(64)
                        }
                        IndyKind::PureBuiltIn | IndyKind::Unknown => indy_param_count.min(64),
                    };

                    let site_idx = call_sites.len();
                    call_sites_by_instr.insert(idx, site_idx);
                    call_site_instr_idx.push(idx);
                    indy_kinds.insert(idx, kind);
                    let owner_str = bsm_owner.unwrap_or_default();
                    call_sites.push(CallArgFlow {
                        site_idx,
                        owner: owner_str.clone(),
                        name: indy.name.as_ref().to_owned(),
                        desc: indy.descriptor.as_ref().to_owned(),
                        args: vec![ArgFlow::default(); arg_slots],
                        receiver_param_bits: 0,
                        receiver_has_this: false,
                        receiver_alloc_ids: 0,
                        receiver_call_sites: BTreeSet::new(),
                        return_alloc_bit: None,
                        targets: resolved_targets,
                        has_external_target,
                        is_own_or_super_init: false,
                        own_or_super_init_safe: false,
                        external_args_safe,
                        is_object_method_indy,
                        objects_callback: None,
                        builder_kind: None,
                        is_string_buffer_site: false,
                    });
                    if !concat_cb_param_positions.is_empty() {
                        let mut cb_sites = Vec::with_capacity(concat_cb_param_positions.len());
                        for p_idx in concat_cb_param_positions {
                            let cb_site_idx = call_sites.len();
                            call_site_instr_idx.push(idx);
                            call_sites.push(CallArgFlow {
                                site_idx: cb_site_idx,
                                owner: owner_str.clone(),
                                name: indy.name.as_ref().to_owned(),
                                desc: indy.descriptor.as_ref().to_owned(),
                                args: Vec::new(),
                                receiver_param_bits: 0,
                                receiver_has_this: false,
                                receiver_alloc_ids: 0,
                                receiver_call_sites: BTreeSet::new(),
                                return_alloc_bit: None,
                                targets: Vec::new(),
                                has_external_target: false,
                                is_own_or_super_init: false,
                                own_or_super_init_safe: false,
                                external_args_safe: true,
                                is_object_method_indy: false,
                                objects_callback: Some(ObjectsCallbackKind::ToString),
                                builder_kind: None,
                                is_string_buffer_site: false,
                            });
                            cb_sites.push((p_idx, cb_site_idx));
                        }
                        string_concat_cb_sites.insert(idx, cb_sites);
                    }
                }
            }
            _ => {}
        }
    }

    if has_varhandle_or_updater_call {
        varhandle_ineligibility.classes.insert(class_name.clone());
        varhandle_ineligibility
            .classes
            .extend(ldc_classes.iter().cloned());
        varhandle_ineligibility
            .classes
            .extend(field_owners.iter().cloned());
    }
    if has_reflective_or_unsafe_write {
        ineligible_all_fields_classes.insert(class_name.clone());
        ineligible_all_fields_classes.extend(ldc_classes);
        ineligible_all_fields_classes.extend(field_owners);
        for pty in parse_descriptor_param_types(&descriptor) {
            if let Some(cls) = pty.strip_prefix('L').and_then(|s| s.strip_suffix(';')) {
                ineligible_all_fields_classes.insert(cls.to_owned());
            }
        }
    }

    // Build intraprocedural CFG separated into normal edges vs exceptional edges, plus
    // backward loop edges (`target_bci <= instr.bci`) and uncaught-exception throwability.
    let mut cfg_normal_succs = vec![Vec::new(); instrs.len()];
    let mut cfg_exc_succs = vec![Vec::new(); instrs.len()];
    let mut instr_may_exit_exc_uncaught = vec![false; instrs.len()];
    let mut backward_edges = Vec::new();
    for (idx, instr) in instrs.iter().enumerate() {
        let falls_through = !matches!(
            instr.opcode,
            OP_GOTO
                | OP_GOTO_W
                | OP_JSR
                | OP_JSR_W
                | OP_RET
                | OP_TABLESWITCH
                | OP_LOOKUPSWITCH
                | OP_IRETURN
                | OP_LRETURN
                | OP_FRETURN
                | OP_DRETURN
                | OP_ARETURN
                | OP_RETURN
                | OP_ATHROW
        );
        if falls_through && idx + 1 < instrs.len() {
            cfg_normal_succs[idx].push(idx + 1);
        }
        for (target_bci, target_idx) in decode_branch_targets(instr, &bci_to_idx) {
            cfg_normal_succs[idx].push(target_idx);
            if target_bci <= instr.bci {
                backward_edges.push((target_idx, idx));
            }
        }
        let mut has_catch_all = false;
        for handler in exception_table {
            if u32::from(handler.start_pc) <= instr.bci && instr.bci < u32::from(handler.end_pc) {
                if handler.catch_type.is_none() {
                    has_catch_all = true;
                }
                if let Some(&h_idx) = bci_to_idx.get(&u32::from(handler.handler_pc)) {
                    cfg_exc_succs[idx].push(h_idx);
                }
            }
        }
        if !has_catch_all && opcode_may_throw_jvm_exception(instr.opcode) {
            instr_may_exit_exc_uncaught[idx] = true;
        }
    }
    // Retain CFG and per-instruction call/sync metadata for all methods so Phase 3b can compute
    // `FLAG_MUST_SYNC` along normal returning paths even for non-looping helpers.

    let site_has_alloc_bit: Vec<bool> = call_sites
        .iter()
        .map(|s| s.return_alloc_bit.is_some())
        .collect();

    let mut observed_obj_arg0_ty: BTreeMap<usize, AType> = BTreeMap::new();
    let mut obj_varargs_arrays: BTreeMap<usize, AVal> = BTreeMap::new();
    let mut obj_extra_vals: BTreeMap<usize, ArgFlow> = BTreeMap::new();
    let mut builder_unconfined_recv: BTreeMap<usize, bool> = BTreeMap::new();
    let mut builder_charseq_ty: BTreeMap<usize, AType> = BTreeMap::new();
    let mut vh_lookup_sites: BTreeMap<usize, (ConstStrSet, ConstStrSet)> = BTreeMap::new();
    let mut direct_vh_target_classes: BTreeSet<String> = BTreeSet::new();
    let mut call_site_visited = vec![false; call_sites.len()];
    let mut call_site_recv_may_be_null = vec![false; call_sites.len()];
    let mut alloc_array_elem_types = vec![AType::Unset; MAX_ALLOC_SITE_BITS];
    let mut alloc_array_aastores = vec![ArgFlow::default(); MAX_ALLOC_SITE_BITS];
    let mut alloc_array_elem_fresh = vec![false; MAX_ALLOC_SITE_BITS];
    let mut alloc_array_elem_non_fresh = vec![false; MAX_ALLOC_SITE_BITS];
    let mut aaload_sites_for_bit = vec![BTreeSet::new(); MAX_ALLOC_SITE_BITS];
    let mut fresh_array_write_allocs = 0u64;
    let mut fresh_array_read_allocs = 0u64;
    let mut fresh_builder_mutated_allocs = 0u64;
    let mut fresh_builder_read_allocs = 0u64;
    let mut fresh_string_buffer_sync_allocs = 0u64;
    let mut non_objects_hash_used_allocs = 0u64;

    // Forward abstract stack/locals simulation with exception_table edges and fallback seeding.
    let init_state = initial_frame_state(method, &class_name, hierarchy, max_locals);
    let mut in_states: Vec<Option<FrameState>> = vec![None; instrs.len()];
    let mut visits = vec![0usize; instrs.len()];
    let mut worklist = VecDeque::new();

    in_states[0] = Some(init_state.clone());
    worklist.push_back(0usize);

    let mut next_unvisited_scan = 0usize;
    loop {
        if worklist.is_empty() {
            while next_unvisited_scan < instrs.len() {
                if in_states[next_unvisited_scan].is_none() {
                    let mut catch_seed = init_state.clone();
                    catch_seed.stack.push(AVal::non_fresh());
                    in_states[next_unvisited_scan] = Some(catch_seed);
                    worklist.push_back(next_unvisited_scan);
                    next_unvisited_scan += 1;
                    break;
                }
                next_unvisited_scan += 1;
            }
            if worklist.is_empty() {
                break;
            }
        }

        let Some(idx) = worklist.pop_front() else {
            break;
        };
        if visits[idx] >= 16 {
            local_this_escapes = true;
            local_arg_escape_bits = u64::MAX;
            returns_non_fresh = true;
            local_flags |= FLAG_READS_SHARED;
            has_non_field_reads_shared = true;
            if returns_ref {
                local_returned_param_bits = u64::MAX;
                if !is_static_method {
                    local_returns_this = true;
                }
            }
            break;
        }
        visits[idx] += 1;

        let Some(mut state) = in_states[idx].clone() else {
            continue;
        };
        let instr = &instrs[idx];
        let prev_escaped_allocs = local_escaped_alloc_ids;

        // Propagate exception_table edges from pre-instruction locals before executing `instr`.
        if !exception_table.is_empty() {
            let mut matched_handlers = Vec::new();
            for handler in exception_table {
                if u32::from(handler.start_pc) <= instr.bci
                    && instr.bci < u32::from(handler.end_pc)
                {
                    if let Some(&h_idx) = bci_to_idx.get(&u32::from(handler.handler_pc)) {
                        matched_handlers.push(h_idx);
                    }
                }
            }
            if !matched_handlers.is_empty() {
                let ex_state = FrameState {
                    stack: vec![AVal::non_fresh()],
                    locals: state.locals.clone(),
                };
                for h_idx in matched_handlers {
                    let changed = match &mut in_states[h_idx] {
                        Some(existing) => existing.join(&ex_state),
                        slot @ None => {
                            *slot = Some(ex_state.clone());
                            true
                        }
                    };
                    if changed {
                        worklist.push_back(h_idx);
                    }
                }
            }
        }

        let mut fallthrough = true;
        match instr.opcode {
            OP_NOP => {}
            OP_ACONST_NULL => {
                state.push1(AVal::null_val());
            }
            OP_ICONST_M1..=OP_ICONST_5
            | OP_FCONST_0..=OP_FCONST_2
            | OP_BIPUSH
            | OP_SIPUSH => {
                state.push1(AVal::non_fresh());
            }
            OP_LDC | OP_LDC_W => {
                let mut v = AVal::non_fresh();
                if let Operand::CpIndex(cp_idx) = instr.operand {
                    if let Some(slot) = cv.cp.slot(cp_idx) {
                        if slot.tag == 8 {
                            v.ty = AType::Class {
                                name: "java/lang/String".to_owned(),
                                exact: true,
                            };
                            if let Ok(s) = cv.cp.string_const(cp_idx) {
                                v.string_const = ConstStrSet::single(s.into_owned());
                            }
                        } else if slot.tag == 7 {
                            v.ty = AType::Class {
                                name: "java/lang/Class".to_owned(),
                                exact: true,
                            };
                            if let Ok(cls) = cv.cp.class_name(cp_idx) {
                                v.class_const = ConstStrSet::single(cls.into_owned());
                            }
                        }
                    }
                }
                state.push1(v);
            }
            OP_LCONST_0 | OP_LCONST_1 | OP_DCONST_0 | OP_DCONST_1 | OP_LDC2_W => {
                state.push2_non_fresh();
            }
            OP_ILOAD | OP_FLOAD | OP_ILOAD_0..=OP_ILOAD_3 | OP_FLOAD_0..=OP_FLOAD_3 => {
                state.push1(AVal::non_fresh());
            }
            OP_LLOAD | OP_DLOAD | OP_LLOAD_0..=OP_LLOAD_3 | OP_DLOAD_0..=OP_DLOAD_3 => {
                state.push2_non_fresh();
            }
            OP_ALOAD => {
                let slot = match instr.operand {
                    Operand::Local(s) => s as usize,
                    _ => 0,
                };
                let v = state.get_local(slot);
                state.push1(v);
            }
            OP_ALOAD_0..=OP_ALOAD_3 => {
                let slot = (instr.opcode - OP_ALOAD_0) as usize;
                let v = state.get_local(slot);
                state.push1(v);
            }
            OP_AALOAD => {
                let _index = state.pop1();
                let arrayref = state.pop1();
                non_objects_hash_used_allocs |= arrayref.alloc_ids;
                let is_tracked_fresh_array = !arrayref.may_be_non_fresh
                    && arrayref.alloc_ids != 0
                    && arrayref.return_call_sites.is_empty()
                    && (local_escaped_alloc_ids & arrayref.alloc_ids) == 0;
                if is_tracked_fresh_array {
                    fresh_array_read_allocs |= arrayref.alloc_ids;
                } else {
                    local_flags |= FLAG_READS_SHARED;
                    has_non_field_reads_shared = true;
                }
                let mut loaded = AVal {
                    may_be_non_fresh: !is_tracked_fresh_array,
                    ty: AType::Unset,
                    class_const: ConstStrSet::Unknown,
                    string_const: ConstStrSet::Unknown,
                    reflected_field_owner: ConstStrSet::Unknown,
                    reflected_field_name: ConstStrSet::Unknown,
                    ..AVal::default()
                };
                if arrayref.alloc_ids != 0 {
                    for b in 0..MAX_ALLOC_SITE_BITS {
                        if (arrayref.alloc_ids & (1u64 << b)) != 0 {
                            aaload_sites_for_bit[b].insert(idx);
                            let entry = &alloc_array_aastores[b];
                            loaded.param_bits |= entry.param_bits;
                            loaded.is_this |= entry.has_this;
                            loaded.alloc_ids |= entry.alloc_ids;
                            loaded.may_be_fresh |= alloc_array_elem_fresh[b];
                            loaded.may_be_non_fresh |= alloc_array_elem_non_fresh[b];
                            loaded
                                .return_call_sites
                                .extend(entry.call_sites.iter().copied());
                            loaded.ty.join(&alloc_array_elem_types[b]);
                        }
                    }
                }
                if matches!(loaded.ty, AType::Unset) {
                    if let AType::Class { name, .. } = &arrayref.ty {
                        if let Some(elem_desc) = name.strip_prefix('[') {
                            if elem_desc.starts_with('[') {
                                loaded.ty = AType::from_descriptor(elem_desc, hierarchy);
                                // Nested sub-arrays from `multianewarray` do not own separate
                                // allocation bits unless an explicit sub-array `aastore` ran.
                                if loaded.alloc_ids == 0 {
                                    loaded.may_be_non_fresh = true;
                                }
                            } else if !is_tracked_fresh_array {
                                loaded.ty = AType::from_descriptor(elem_desc, hierarchy);
                            }
                        }
                    }
                }
                if matches!(loaded.ty, AType::Unset) {
                    loaded.ty = if is_tracked_fresh_array {
                        AType::Null
                    } else {
                        AType::Unknown
                    };
                }
                state.push1(loaded);
            }
            OP_IALOAD..=OP_SALOAD => {
                state.pop_n(2);
                if instr.opcode == OP_LALOAD || instr.opcode == OP_DALOAD {
                    state.push2_non_fresh();
                } else {
                    state.push1(AVal::non_fresh());
                }
            }
            OP_ISTORE | OP_FSTORE => {
                let slot = match instr.operand {
                    Operand::Local(s) => s as usize,
                    _ => 0,
                };
                let _ = state.pop1();
                state.set_local(slot, AVal::non_fresh());
            }
            OP_ISTORE_0..=OP_ISTORE_3 => {
                let slot = (instr.opcode - OP_ISTORE_0) as usize;
                let _ = state.pop1();
                state.set_local(slot, AVal::non_fresh());
            }
            OP_FSTORE_0..=OP_FSTORE_3 => {
                let slot = (instr.opcode - OP_FSTORE_0) as usize;
                let _ = state.pop1();
                state.set_local(slot, AVal::non_fresh());
            }
            OP_LSTORE | OP_DSTORE => {
                let slot = match instr.operand {
                    Operand::Local(s) => s as usize,
                    _ => 0,
                };
                state.pop_n(2);
                state.set_local(slot, AVal::non_fresh());
                state.set_local(slot + 1, AVal::non_fresh());
            }
            OP_LSTORE_0..=OP_LSTORE_3 => {
                let slot = (instr.opcode - OP_LSTORE_0) as usize;
                state.pop_n(2);
                state.set_local(slot, AVal::non_fresh());
                state.set_local(slot + 1, AVal::non_fresh());
            }
            OP_DSTORE_0..=OP_DSTORE_3 => {
                let slot = (instr.opcode - OP_DSTORE_0) as usize;
                state.pop_n(2);
                state.set_local(slot, AVal::non_fresh());
                state.set_local(slot + 1, AVal::non_fresh());
            }
            OP_ASTORE => {
                let slot = match instr.operand {
                    Operand::Local(s) => s as usize,
                    _ => 0,
                };
                let v = state.pop1();
                state.set_local(slot, v);
            }
            OP_ASTORE_0..=OP_ASTORE_3 => {
                let slot = (instr.opcode - OP_ASTORE_0) as usize;
                let v = state.pop1();
                state.set_local(slot, v);
            }
            OP_IASTORE..=OP_SASTORE => {
                let val = if instr.opcode == OP_LASTORE || instr.opcode == OP_DASTORE {
                    state.pop_n(2);
                    AVal::non_fresh()
                } else {
                    state.pop1()
                };
                let _index = state.pop1();
                let arrayref = state.pop1();
                non_objects_hash_used_allocs |= val.alloc_ids;
                if !arrayref.may_be_non_fresh
                    && arrayref.alloc_ids != 0
                    && arrayref.return_call_sites.is_empty()
                {
                    fresh_array_write_allocs |= arrayref.alloc_ids;
                    if instr.opcode == OP_AASTORE {
                        for b in 0..MAX_ALLOC_SITE_BITS {
                            if (arrayref.alloc_ids & (1u64 << b)) != 0 {
                                let ty_changed = alloc_array_elem_types[b].join(&val.ty);
                                let entry = &mut alloc_array_aastores[b];
                                let old_params = entry.param_bits;
                                let old_this = entry.has_this;
                                let old_allocs = entry.alloc_ids;
                                let old_sites_len = entry.call_sites.len();
                                let old_ef = alloc_array_elem_fresh[b];
                                let old_enf = alloc_array_elem_non_fresh[b];
                                entry.param_bits |= val.param_bits;
                                entry.has_this |= val.is_this;
                                entry.alloc_ids |= val.alloc_ids;
                                entry.is_ref = true;
                                alloc_array_elem_fresh[b] |= val.may_be_fresh;
                                alloc_array_elem_non_fresh[b] |= val.may_be_non_fresh;
                                for &cs in &val.return_call_sites {
                                    if !site_has_alloc_bit.get(cs).copied().unwrap_or(false) {
                                        entry.call_sites.insert(cs);
                                    }
                                }
                                let changed = ty_changed
                                    || entry.param_bits != old_params
                                    || entry.has_this != old_this
                                    || entry.alloc_ids != old_allocs
                                    || entry.call_sites.len() != old_sites_len
                                    || alloc_array_elem_fresh[b] != old_ef
                                    || alloc_array_elem_non_fresh[b] != old_enf;
                                if changed {
                                    for &load_idx in &aaload_sites_for_bit[b] {
                                        if load_idx != idx && !worklist.contains(&load_idx) {
                                            worklist.push_back(load_idx);
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else {
                    local_flags |= FLAG_WRITES_SHARED;
                    has_non_field_writes_shared = true;
                    if instr.opcode == OP_AASTORE {
                        mark_val_escaped(
                            &val,
                            &site_has_alloc_bit,
                            &mut local_this_escapes,
                            &mut local_arg_escape_bits,
                            &mut local_escaped_alloc_ids,
                            &mut local_escaped_call_sites,
                        );
                    }
                }
            }
            OP_POP => {
                let _ = state.pop1();
            }
            OP_POP2 => state.pop_n(2),
            OP_DUP => {
                let v1 = state.pop1();
                state.push1(v1.clone());
                state.push1(v1);
            }
            OP_DUP_X1 => {
                let v1 = state.pop1();
                let v2 = state.pop1();
                state.push1(v1.clone());
                state.push1(v2);
                state.push1(v1);
            }
            OP_DUP_X2 => {
                let v1 = state.pop1();
                let v2 = state.pop1();
                let v3 = state.pop1();
                state.push1(v1.clone());
                state.push1(v3);
                state.push1(v2);
                state.push1(v1);
            }
            OP_DUP2 => {
                let v1 = state.pop1();
                let v2 = state.pop1();
                state.push1(v2.clone());
                state.push1(v1.clone());
                state.push1(v2);
                state.push1(v1);
            }
            OP_DUP2_X1 => {
                let v1 = state.pop1();
                let v2 = state.pop1();
                let v3 = state.pop1();
                state.push1(v2.clone());
                state.push1(v1.clone());
                state.push1(v3);
                state.push1(v2);
                state.push1(v1);
            }
            OP_DUP2_X2 => {
                let v1 = state.pop1();
                let v2 = state.pop1();
                let v3 = state.pop1();
                let v4 = state.pop1();
                state.push1(v2.clone());
                state.push1(v1.clone());
                state.push1(v4);
                state.push1(v3);
                state.push1(v2);
                state.push1(v1);
            }
            OP_SWAP => {
                let v1 = state.pop1();
                let v2 = state.pop1();
                state.push1(v1);
                state.push1(v2);
            }
            OP_IADD..=OP_DREM | OP_IAND..=OP_LXOR => {
                let is_long_or_double_binop = instr.opcode % 2 == 1;
                if is_long_or_double_binop {
                    state.pop_n(4);
                    state.push2_non_fresh();
                } else {
                    state.pop_n(2);
                    state.push1(AVal::non_fresh());
                }
            }
            OP_ISHL | OP_ISHR | OP_IUSHR => {
                state.pop_n(2);
                state.push1(AVal::non_fresh());
            }
            OP_LSHL | OP_LSHR | OP_LUSHR => {
                state.pop_n(3);
                state.push2_non_fresh();
            }
            OP_INEG | OP_FNEG => {
                state.pop_n(1);
                state.push1(AVal::non_fresh());
            }
            OP_LNEG | OP_DNEG => {
                state.pop_n(2);
                state.push2_non_fresh();
            }
            OP_IINC => {}
            OP_I2L | OP_I2D | OP_F2L | OP_F2D => {
                state.pop_n(1);
                state.push2_non_fresh();
            }
            OP_I2F | OP_F2I | OP_I2B..=OP_I2S => {
                state.pop_n(1);
                state.push1(AVal::non_fresh());
            }
            OP_L2I | OP_L2F | OP_D2I | OP_D2F => {
                state.pop_n(2);
                state.push1(AVal::non_fresh());
            }
            OP_L2D | OP_D2L => {
                state.pop_n(2);
                state.push2_non_fresh();
            }
            OP_LCMP | OP_DCMPL | OP_DCMPG => {
                state.pop_n(4);
                state.push1(AVal::non_fresh());
            }
            OP_FCMPL | OP_FCMPG => {
                state.pop_n(2);
                state.push1(AVal::non_fresh());
            }
            OP_IFEQ..=OP_IFLE | OP_IFNULL | OP_IFNONNULL => {
                state.pop_n(1);
            }
            OP_IF_ICMPEQ..=OP_IF_ACMPNE => {
                state.pop_n(2);
            }
            OP_GOTO | OP_GOTO_W => {
                fallthrough = false;
            }
            OP_JSR | OP_JSR_W => {
                state.push1(AVal::non_fresh());
                fallthrough = false;
            }
            OP_RET => {
                fallthrough = false;
            }
            OP_TABLESWITCH | OP_LOOKUPSWITCH => {
                state.pop_n(1);
                fallthrough = false;
            }
            OP_IRETURN | OP_FRETURN | OP_RETURN => {
                if instr.opcode != OP_RETURN {
                    state.pop_n(1);
                }
                fallthrough = false;
            }
            OP_LRETURN | OP_DRETURN => {
                state.pop_n(2);
                fallthrough = false;
            }
            OP_ARETURN => {
                let val = state.pop1();
                non_objects_hash_used_allocs |= val.alloc_ids;
                if val.is_this {
                    local_this_escapes = true;
                    local_returns_this = true;
                }
                has_areturn = true;
                if val.may_be_non_fresh
                    || val.is_this
                    || (!val.may_be_fresh && val.return_call_sites.is_empty())
                {
                    returns_non_fresh = true;
                }
                returned_alloc_ids |= val.alloc_ids;
                local_returned_param_bits |= val.param_bits;
                return_call_sites.extend(val.return_call_sites.iter().copied());
                fallthrough = false;
            }
            OP_GETSTATIC => {
                if let Operand::CpIndex(cp_idx) = instr.operand {
                    let mref = cv.cp.member_ref(cp_idx)?;
                    let fdesc = mref.descriptor.as_ref();
                    if is_two_slot_type(fdesc) {
                        state.push2_non_fresh();
                    } else {
                        let mut v = AVal::non_fresh();
                        if is_ref_type_desc(fdesc) {
                            v.ty = AType::from_descriptor(fdesc, hierarchy);
                        }
                        state.push1(v);
                    }
                } else {
                    state.push1(AVal::non_fresh());
                }
            }
            OP_GETFIELD => {
                let _ = state.pop1();
                if let Operand::CpIndex(cp_idx) = instr.operand {
                    let mref = cv.cp.member_ref(cp_idx)?;
                    let fdesc = mref.descriptor.as_ref();
                    if is_two_slot_type(fdesc) {
                        state.push2_non_fresh();
                    } else {
                        let mut v = AVal::non_fresh();
                        if is_ref_type_desc(fdesc) {
                            v.ty = AType::from_descriptor(fdesc, hierarchy);
                        }
                        state.push1(v);
                    }
                } else {
                    state.push1(AVal::non_fresh());
                }
            }
            OP_PUTSTATIC => {
                if let Operand::CpIndex(cp_idx) = instr.operand {
                    let mref = cv.cp.member_ref(cp_idx)?;
                    if is_two_slot_type(mref.descriptor.as_ref()) {
                        state.pop_n(2);
                    } else {
                        let val = state.pop1();
                        non_objects_hash_used_allocs |= val.alloc_ids;
                        mark_val_escaped(
                            &val,
                            &site_has_alloc_bit,
                            &mut local_this_escapes,
                            &mut local_arg_escape_bits,
                            &mut local_escaped_alloc_ids,
                            &mut local_escaped_call_sites,
                        );
                    }
                } else {
                    let val = state.pop1();
                    non_objects_hash_used_allocs |= val.alloc_ids;
                    mark_val_escaped(
                        &val,
                        &site_has_alloc_bit,
                        &mut local_this_escapes,
                        &mut local_arg_escape_bits,
                        &mut local_escaped_alloc_ids,
                        &mut local_escaped_call_sites,
                    );
                }
            }
            OP_PUTFIELD => {
                let mut putfield_fid = None;
                if let Operand::CpIndex(cp_idx) = instr.operand {
                    let mref = cv.cp.member_ref(cp_idx)?;
                    if is_two_slot_type(mref.descriptor.as_ref()) {
                        state.pop_n(2);
                    } else {
                        let val = state.pop1();
                        non_objects_hash_used_allocs |= val.alloc_ids;
                        mark_val_escaped(
                            &val,
                            &site_has_alloc_bit,
                            &mut local_this_escapes,
                            &mut local_arg_escape_bits,
                            &mut local_escaped_alloc_ids,
                            &mut local_escaped_call_sites,
                        );
                    }
                    if method_name == "<init>" {
                        putfield_fid = Some(resolve_declared_field(
                            hierarchy,
                            declared_fields,
                            mref.owner.as_ref(),
                            mref.name.as_ref(),
                            mref.descriptor.as_ref(),
                        ));
                    }
                } else {
                    let val = state.pop1();
                    non_objects_hash_used_allocs |= val.alloc_ids;
                    mark_val_escaped(
                        &val,
                        &site_has_alloc_bit,
                        &mut local_this_escapes,
                        &mut local_arg_escape_bits,
                        &mut local_escaped_alloc_ids,
                        &mut local_escaped_call_sites,
                    );
                }
                let objectref = state.pop1();
                non_objects_hash_used_allocs |= objectref.alloc_ids;
                if let Some(fid) = putfield_fid {
                    if fid.owner == class_name {
                        if objectref.is_strictly_this() {
                            init_this_putfields.insert(fid);
                        } else {
                            init_non_this_putfields.insert(fid);
                        }
                    }
                }
            }
            OP_INVOKEVIRTUAL | OP_INVOKESPECIAL | OP_INVOKESTATIC | OP_INVOKEINTERFACE => {
                let cp_idx = match instr.operand {
                    Operand::CpIndex(i) => i,
                    Operand::InvokeInterface { cp_index, .. } => cp_index,
                    _ => 0,
                };
                if cp_idx != 0 {
                    let mref = cv.cp.member_ref(cp_idx)?;
                    let desc = mref.descriptor.as_ref();
                    let param_types = parse_descriptor_param_types(desc);
                    let mut popped_args = Vec::with_capacity(param_types.len());
                    for pty in param_types.iter().rev() {
                        if is_two_slot_type(pty) {
                            state.pop_n(2);
                            popped_args.push(AVal::non_fresh());
                        } else {
                            popped_args.push(state.pop1());
                        }
                    }
                    popped_args.reverse();

                    let receiver = if instr.opcode != OP_INVOKESTATIC {
                        Some(state.pop1())
                    } else {
                        None
                    };

                    if let Some((cls_idx_opt, name_idx_opt, is_reflect_field)) =
                        varhandle_lookup_arg_positions(
                            mref.owner.as_ref(),
                            mref.name.as_ref(),
                            popped_args.len(),
                        )
                    {
                        let (cls_const, name_const) = if is_reflect_field {
                            let arg_val = cls_idx_opt.and_then(|i| popped_args.get(i));
                            (
                                arg_val
                                    .map(|v| v.reflected_field_owner.clone())
                                    .unwrap_or(ConstStrSet::Unknown),
                                arg_val
                                    .map(|v| v.reflected_field_name.clone())
                                    .unwrap_or(ConstStrSet::Unknown),
                            )
                        } else {
                            (
                                cls_idx_opt
                                    .and_then(|i| popped_args.get(i))
                                    .map(|v| v.class_const.clone())
                                    .unwrap_or(ConstStrSet::Unknown),
                                name_idx_opt
                                    .and_then(|i| popped_args.get(i))
                                    .map(|v| v.string_const.clone())
                                    .unwrap_or(ConstStrSet::Unknown),
                            )
                        };
                        let entry = vh_lookup_sites
                            .entry(idx)
                            .or_insert((ConstStrSet::Unset, ConstStrSet::Unset));
                        entry.0.join(&cls_const);
                        entry.1.join(&name_const);
                    } else if mref.owner.as_ref() == "java/lang/invoke/VarHandle"
                        || (mref.owner.as_ref().starts_with("java/util/concurrent/atomic/Atomic")
                            && mref.owner.as_ref().ends_with("FieldUpdater")
                            && mref.name.as_ref() != "newUpdater")
                    {
                        for arg_val in &popped_args {
                            match &arg_val.ty {
                                AType::Class { name, .. }
                                    if !is_open_world_owner(name) && !name.starts_with('[') =>
                                {
                                    direct_vh_target_classes.insert(name.clone());
                                }
                                AType::Union(items) => {
                                    for (name, _) in items {
                                        if !is_open_world_owner(name) && !name.starts_with('[') {
                                            direct_vh_target_classes.insert(name.clone());
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }

                    if let Some(&site_idx) = call_sites_by_instr.get(&idx) {
                        call_site_visited[site_idx] = true;
                        if let Some(ref recv) = receiver {
                            let recv_may_be_null = !(recv.is_strictly_this()
                                || (!recv.may_be_non_fresh
                                    && recv.alloc_ids != 0
                                    && recv.return_call_sites.is_empty()
                                    && !matches!(recv.ty, AType::Null | AType::Unknown | AType::Unset)));
                            if recv_may_be_null {
                                call_site_recv_may_be_null[site_idx] = true;
                            }
                        }

                        let builder_kind = call_sites[site_idx].builder_kind;
                        let is_string_buffer_site = call_sites[site_idx].is_string_buffer_site;
                        if let Some(bk) = builder_kind {
                            for arg_val in &popped_args {
                                non_objects_hash_used_allocs |= arg_val.alloc_ids;
                            }
                            if let Some(ref recv) = receiver {
                                non_objects_hash_used_allocs |= recv.alloc_ids;
                            }
                            let recv_confined = receiver.as_ref().is_some_and(|recv| {
                                !recv.may_be_non_fresh
                                    && !recv.is_this
                                    && recv.param_bits == 0
                                    && recv.alloc_ids != 0
                                    && recv.return_call_sites.is_empty()
                                    && (local_escaped_alloc_ids & recv.alloc_ids) == 0
                            });
                            if recv_confined {
                                builder_unconfined_recv.entry(site_idx).or_insert(false);
                                if let Some(ref recv) = receiver {
                                    if bk.is_mutator() {
                                        fresh_builder_mutated_allocs |= recv.alloc_ids;
                                    } else if !bk.is_ctor() {
                                        fresh_builder_read_allocs |= recv.alloc_ids;
                                    }
                                    if is_string_buffer_site && !bk.is_ctor() {
                                        fresh_string_buffer_sync_allocs |= recv.alloc_ids;
                                    }
                                }
                            } else {
                                builder_unconfined_recv.insert(site_idx, true);
                                if let Some(ref recv) = receiver {
                                    mark_val_escaped(
                                        recv,
                                        &site_has_alloc_bit,
                                        &mut local_this_escapes,
                                        &mut local_arg_escape_bits,
                                        &mut local_escaped_alloc_ids,
                                        &mut local_escaped_call_sites,
                                    );
                                }
                            }
                            if let Some(arg_pos) = bk.charseq_arg_pos() {
                                if let Some(arg_val) = popped_args.get(arg_pos) {
                                    builder_charseq_ty
                                        .entry(site_idx)
                                        .or_default()
                                        .join(&arg_val.ty);
                                }
                            }
                            if let Some(obj_pos) = bk.obj_arg_pos() {
                                if let (Some(&cb_site_idx), Some(arg_val)) =
                                    (builder_cb_sites.get(&idx), popped_args.get(obj_pos))
                                {
                                    record_callback_arg_flow(
                                        cb_site_idx,
                                        arg_val,
                                        &site_has_alloc_bit,
                                        &mut call_site_visited,
                                        &mut observed_obj_arg0_ty,
                                        &mut call_sites,
                                    );
                                }
                            } else {
                                let site = &mut call_sites[site_idx];
                                for (p_idx, (arg_val, pty)) in
                                    popped_args.iter().zip(param_types.iter()).enumerate()
                                {
                                    if let Some(slot) = site.args.get_mut(p_idx) {
                                        slot.param_bits |= arg_val.param_bits;
                                        slot.has_this |= arg_val.is_this;
                                        slot.alloc_ids |= arg_val.alloc_ids;
                                        slot.is_ref = is_ref_type_desc(pty);
                                        for &cs in &arg_val.return_call_sites {
                                            if !site_has_alloc_bit
                                                .get(cs)
                                                .copied()
                                                .unwrap_or(false)
                                            {
                                                slot.call_sites.insert(cs);
                                            }
                                        }
                                    }
                                }
                                if let Some(ref recv) = receiver {
                                    site.receiver_param_bits |= recv.param_bits;
                                    site.receiver_has_this |= recv.is_this;
                                    site.receiver_alloc_ids |= recv.alloc_ids;
                                    for &cs in &recv.return_call_sites {
                                        if !site_has_alloc_bit.get(cs).copied().unwrap_or(false) {
                                            site.receiver_call_sites.insert(cs);
                                        }
                                    }
                                }
                            }
                        } else {
                            let site = &mut call_sites[site_idx];
                            if site.objects_callback != Some(ObjectsCallbackKind::HashVarargs) {
                                for arg_val in &popped_args {
                                    non_objects_hash_used_allocs |= arg_val.alloc_ids;
                                }
                                if let Some(ref recv) = receiver {
                                    non_objects_hash_used_allocs |= recv.alloc_ids;
                                }
                            }
                            if let Some(cb_kind) = site.objects_callback {
                                match cb_kind {
                                    ObjectsCallbackKind::HashCode => {
                                        if let Some(arg0) = popped_args.first() {
                                            observed_obj_arg0_ty
                                                .entry(site_idx)
                                                .or_default()
                                                .join(&arg0.ty);
                                            site.receiver_param_bits |= arg0.param_bits;
                                            site.receiver_has_this |= arg0.is_this;
                                            site.receiver_alloc_ids |= arg0.alloc_ids;
                                            for &cs in &arg0.return_call_sites {
                                                if !site_has_alloc_bit
                                                    .get(cs)
                                                    .copied()
                                                    .unwrap_or(false)
                                                {
                                                    site.receiver_call_sites.insert(cs);
                                                }
                                            }
                                        }
                                    }
                                    ObjectsCallbackKind::ToString => {
                                        if let Some(arg0) = popped_args.first() {
                                            observed_obj_arg0_ty
                                                .entry(site_idx)
                                                .or_default()
                                                .join(&arg0.ty);
                                            site.receiver_param_bits |= arg0.param_bits;
                                            site.receiver_has_this |= arg0.is_this;
                                            site.receiver_alloc_ids |= arg0.alloc_ids;
                                            for &cs in &arg0.return_call_sites {
                                                if !site_has_alloc_bit
                                                    .get(cs)
                                                    .copied()
                                                    .unwrap_or(false)
                                                {
                                                    site.receiver_call_sites.insert(cs);
                                                }
                                            }
                                        }
                                        if let Some(arg1) = popped_args.get(1) {
                                            let entry =
                                                obj_extra_vals.entry(site_idx).or_default();
                                            entry.param_bits |= arg1.param_bits;
                                            entry.has_this |= arg1.is_this;
                                            entry.alloc_ids |= arg1.alloc_ids;
                                            entry.is_ref = true;
                                            for &cs in &arg1.return_call_sites {
                                                if !site_has_alloc_bit
                                                    .get(cs)
                                                    .copied()
                                                    .unwrap_or(false)
                                                {
                                                    entry.call_sites.insert(cs);
                                                }
                                            }
                                        }
                                    }
                                    ObjectsCallbackKind::Equals
                                    | ObjectsCallbackKind::DeepEquals => {
                                        if let Some(arg0) = popped_args.first() {
                                            observed_obj_arg0_ty
                                                .entry(site_idx)
                                                .or_default()
                                                .join(&arg0.ty);
                                            site.receiver_param_bits |= arg0.param_bits;
                                            site.receiver_has_this |= arg0.is_this;
                                            site.receiver_alloc_ids |= arg0.alloc_ids;
                                            for &cs in &arg0.return_call_sites {
                                                if !site_has_alloc_bit
                                                    .get(cs)
                                                    .copied()
                                                    .unwrap_or(false)
                                                {
                                                    site.receiver_call_sites.insert(cs);
                                                }
                                            }
                                        }
                                        if let Some(arg1) = popped_args.get(1) {
                                            if let Some(slot) = site.args.get_mut(0) {
                                                slot.param_bits |= arg1.param_bits;
                                                slot.has_this |= arg1.is_this;
                                                slot.alloc_ids |= arg1.alloc_ids;
                                                slot.is_ref = true;
                                                for &cs in &arg1.return_call_sites {
                                                    if !site_has_alloc_bit
                                                        .get(cs)
                                                        .copied()
                                                        .unwrap_or(false)
                                                    {
                                                        slot.call_sites.insert(cs);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    ObjectsCallbackKind::HashVarargs => {
                                        if let Some(arr_val) = popped_args.first() {
                                            obj_varargs_arrays
                                                .entry(site_idx)
                                                .and_modify(|existing| {
                                                    existing.join(arr_val);
                                                })
                                                .or_insert_with(|| arr_val.clone());
                                        }
                                    }
                                    ObjectsCallbackKind::FillInStackTrace => {}
                                }
                            } else {
                                for (p_idx, (arg_val, pty)) in
                                    popped_args.iter().zip(param_types.iter()).enumerate()
                                {
                                    let is_ref = is_ref_type_desc(pty);
                                    if let Some(slot) = site.args.get_mut(p_idx) {
                                        slot.param_bits |= arg_val.param_bits;
                                        slot.has_this |= arg_val.is_this;
                                        slot.alloc_ids |= arg_val.alloc_ids;
                                        slot.is_ref = is_ref;
                                        for &cs in &arg_val.return_call_sites {
                                            if !site_has_alloc_bit
                                                .get(cs)
                                                .copied()
                                                .unwrap_or(false)
                                            {
                                                slot.call_sites.insert(cs);
                                            }
                                        }
                                    } else if !site.targets.is_empty() {
                                        mark_val_escaped(
                                            arg_val,
                                            &site_has_alloc_bit,
                                            &mut local_this_escapes,
                                            &mut local_arg_escape_bits,
                                            &mut local_escaped_alloc_ids,
                                            &mut local_escaped_call_sites,
                                        );
                                    }
                                    if site.has_external_target && !site.external_args_safe {
                                        mark_val_escaped(
                                            arg_val,
                                            &site_has_alloc_bit,
                                            &mut local_this_escapes,
                                            &mut local_arg_escape_bits,
                                            &mut local_escaped_alloc_ids,
                                            &mut local_escaped_call_sites,
                                        );
                                    }
                                }
                                if let Some(ref recv) = receiver {
                                    site.receiver_param_bits |= recv.param_bits;
                                    site.receiver_has_this |= recv.is_this;
                                    site.receiver_alloc_ids |= recv.alloc_ids;
                                    for &cs in &recv.return_call_sites {
                                        if !site_has_alloc_bit.get(cs).copied().unwrap_or(false) {
                                            site.receiver_call_sites.insert(cs);
                                        }
                                    }
                                    if site.has_external_target {
                                        let skip_escape = if site.is_own_or_super_init {
                                            site.own_or_super_init_safe
                                        } else {
                                            site.external_args_safe
                                        };
                                        if !skip_escape {
                                            mark_val_escaped(
                                                recv,
                                                &site_has_alloc_bit,
                                                &mut local_this_escapes,
                                                &mut local_arg_escape_bits,
                                                &mut local_escaped_alloc_ids,
                                                &mut local_escaped_call_sites,
                                            );
                                        }
                                    }
                                }
                                if let Some(&cb_site_idx) = cause_to_string_cb_sites.get(&idx) {
                                    call_site_visited[cb_site_idx] = true;
                                    if let Some(arg0) = popped_args.first() {
                                        record_callback_arg_flow(
                                            cb_site_idx,
                                            arg0,
                                            &site_has_alloc_bit,
                                            &mut call_site_visited,
                                            &mut observed_obj_arg0_ty,
                                            &mut call_sites,
                                        );
                                    }
                                }
                                if let Some(&cb_site_idx) = fill_in_stack_trace_cb_sites.get(&idx)
                                {
                                    call_site_visited[cb_site_idx] = true;
                                    if let Some(ref recv) = receiver {
                                        record_callback_arg_flow(
                                            cb_site_idx,
                                            recv,
                                            &site_has_alloc_bit,
                                            &mut call_site_visited,
                                            &mut observed_obj_arg0_ty,
                                            &mut call_sites,
                                        );
                                    }
                                }
                            }
                        }

                        let ret = descriptor_return_type(desc);
                        if ret != "V" {
                            if is_two_slot_type(ret) {
                                state.push2_non_fresh();
                            } else if is_ref_return_type(desc) {
                                if builder_kind.is_some()
                                    && ret == format!("L{};", mref.owner.as_ref())
                                {
                                    if let Some(mut recv_val) = receiver {
                                        recv_val.ty = AType::Class {
                                            name: mref.owner.as_ref().to_owned(),
                                            exact: true,
                                        };
                                        state.push1(recv_val);
                                    } else {
                                        state.push1(AVal::non_fresh());
                                    }
                                } else {
                                    let site = &call_sites[site_idx];
                                    let mut ret_ty = AType::from_descriptor(ret, hierarchy);
                                    let mut ret_cls_const = ConstStrSet::Unknown;
                                    let mut ret_str_const = ConstStrSet::Unknown;
                                    let mut ret_rf_owner = ConstStrSet::Unknown;
                                    let mut ret_rf_name = ConstStrSet::Unknown;
                                    if mref.owner.as_ref() == "java/util/Objects" {
                                        if mref.name.as_ref() == "requireNonNull"
                                            && !desc.contains("Ljava/util/function/Supplier;")
                                        {
                                            if let Some(arg0) = popped_args.first() {
                                                ret_ty = arg0.ty.clone();
                                                ret_cls_const = arg0.class_const.clone();
                                                ret_str_const = arg0.string_const.clone();
                                                ret_rf_owner = arg0.reflected_field_owner.clone();
                                                ret_rf_name = arg0.reflected_field_name.clone();
                                            }
                                        } else if mref.name.as_ref() == "requireNonNullElse" {
                                            if let (Some(a0), Some(a1)) =
                                                (popped_args.first(), popped_args.get(1))
                                            {
                                                let mut joined = a0.ty.clone();
                                                joined.join(&a1.ty);
                                                ret_ty = joined;
                                                ret_cls_const = a0.class_const.clone();
                                                ret_cls_const.join(&a1.class_const);
                                                ret_str_const = a0.string_const.clone();
                                                ret_str_const.join(&a1.string_const);
                                                ret_rf_owner = a0.reflected_field_owner.clone();
                                                ret_rf_owner.join(&a1.reflected_field_owner);
                                                ret_rf_name = a0.reflected_field_name.clone();
                                                ret_rf_name.join(&a1.reflected_field_name);
                                            }
                                        }
                                    } else if mref.owner.as_ref() == "java/lang/Class" {
                                        if matches!(
                                            mref.name.as_ref(),
                                            "getDeclaredField" | "getField"
                                        ) && desc == "(Ljava/lang/String;)Ljava/lang/reflect/Field;"
                                        {
                                            if let (Some(recv), Some(arg0)) =
                                                (receiver.as_ref(), popped_args.first())
                                            {
                                                ret_rf_owner = recv.class_const.clone();
                                                ret_rf_name = arg0.string_const.clone();
                                            }
                                        } else if mref.name.as_ref() == "forName"
                                            && matches!(
                                                desc,
                                                "(Ljava/lang/String;)Ljava/lang/Class;"
                                                    | "(Ljava/lang/String;ZLjava/lang/ClassLoader;)Ljava/lang/Class;"
                                            )
                                        {
                                            if let Some(arg0) = popped_args.first() {
                                                if let Some(names) =
                                                    arg0.string_const.exact_non_empty()
                                                {
                                                    let internal_names: BTreeSet<String> = names
                                                        .iter()
                                                        .map(|s| s.replace('.', "/"))
                                                        .collect();
                                                    ret_cls_const =
                                                        ConstStrSet::Exact(internal_names);
                                                }
                                            }
                                        }
                                    }
                                    let mut res_val = AVal::call_result(
                                        site_idx,
                                        instr_alloc_bit[idx],
                                        builder_kind.is_some()
                                            || site.has_external_target
                                            || site.targets.is_empty(),
                                        ret_ty,
                                    );
                                    res_val.class_const = ret_cls_const;
                                    res_val.string_const = ret_str_const;
                                    res_val.reflected_field_owner = ret_rf_owner;
                                    res_val.reflected_field_name = ret_rf_name;
                                    if site.objects_callback == Some(ObjectsCallbackKind::ToString) {
                                        if let Some(default_str) = popped_args.get(1) {
                                            res_val.param_bits |= default_str.param_bits;
                                            res_val.is_this |= default_str.is_this;
                                            res_val.alloc_ids |= default_str.alloc_ids;
                                            for &cs in &default_str.return_call_sites {
                                                if !site_has_alloc_bit
                                                    .get(cs)
                                                    .copied()
                                                    .unwrap_or(false)
                                                {
                                                    res_val.return_call_sites.insert(cs);
                                                }
                                            }
                                        }
                                    }
                                    state.push1(res_val);
                                }
                            } else {
                                state.push1(AVal::non_fresh());
                            }
                        }
                    }
                }
            }
            OP_INVOKEDYNAMIC => {
                if let Operand::InvokeDynamic { cp_index } = instr.operand {
                    let indy = cv.cp.invoke_dynamic(cp_index)?;
                    let desc = indy.descriptor.as_ref();
                    let param_types = parse_descriptor_param_types(desc);
                    let mut popped_args = Vec::with_capacity(param_types.len());
                    for pty in param_types.iter().rev() {
                        if is_two_slot_type(pty) {
                            state.pop_n(2);
                            popped_args.push(AVal::non_fresh());
                        } else {
                            popped_args.push(state.pop1());
                        }
                    }
                    popped_args.reverse();

                    for arg_val in &popped_args {
                        non_objects_hash_used_allocs |= arg_val.alloc_ids;
                    }
                    let kind = indy_kinds.get(&idx).copied().unwrap_or(IndyKind::Unknown);
                    if let Some(&site_idx) = call_sites_by_instr.get(&idx) {
                        call_site_visited[site_idx] = true;
                        let site = &mut call_sites[site_idx];
                        match kind {
                            IndyKind::PureBuiltIn => {
                                if let Some(cb_sites) = string_concat_cb_sites.get(&idx) {
                                    for &(p_idx, cb_site_idx) in cb_sites {
                                        call_site_visited[cb_site_idx] = true;
                                        if let Some(arg_val) = popped_args.get(p_idx) {
                                            record_callback_arg_flow(
                                                cb_site_idx,
                                                arg_val,
                                                &site_has_alloc_bit,
                                                &mut call_site_visited,
                                                &mut observed_obj_arg0_ty,
                                                &mut call_sites,
                                            );
                                        }
                                    }
                                }
                            }
                            IndyKind::ObjectMethod { is_equals } => {
                                if let Some(recv) = popped_args.first() {
                                    site.receiver_param_bits |= recv.param_bits;
                                    site.receiver_has_this |= recv.is_this;
                                    site.receiver_alloc_ids |= recv.alloc_ids;
                                    for &cs in &recv.return_call_sites {
                                        if !site_has_alloc_bit.get(cs).copied().unwrap_or(false) {
                                            site.receiver_call_sites.insert(cs);
                                        }
                                    }
                                    if site.has_external_target && !site.external_args_safe {
                                        mark_val_escaped(
                                            recv,
                                            &site_has_alloc_bit,
                                            &mut local_this_escapes,
                                            &mut local_arg_escape_bits,
                                            &mut local_escaped_alloc_ids,
                                            &mut local_escaped_call_sites,
                                        );
                                    }
                                }
                                if is_equals {
                                    if let Some(other) = popped_args.get(1) {
                                        if let Some(slot) = site.args.get_mut(0) {
                                            slot.param_bits |= other.param_bits;
                                            slot.has_this |= other.is_this;
                                            slot.alloc_ids |= other.alloc_ids;
                                            slot.is_ref = true;
                                            for &cs in &other.return_call_sites {
                                                if !site_has_alloc_bit.get(cs).copied().unwrap_or(false) {
                                                    slot.call_sites.insert(cs);
                                                }
                                            }
                                        }
                                        if site.has_external_target && !site.external_args_safe {
                                            mark_val_escaped(
                                                other,
                                                &site_has_alloc_bit,
                                                &mut local_this_escapes,
                                                &mut local_arg_escape_bits,
                                                &mut local_escaped_alloc_ids,
                                                &mut local_escaped_call_sites,
                                            );
                                        }
                                    }
                                }
                            }
                            IndyKind::Lambda { is_instance_impl } => {
                                let (args_slice, arg_param_types): (&[AVal], &[&str]) =
                                    if is_instance_impl {
                                        if let Some(recv) = popped_args.first() {
                                            site.receiver_param_bits |= recv.param_bits;
                                            site.receiver_has_this |= recv.is_this;
                                            site.receiver_alloc_ids |= recv.alloc_ids;
                                            for &cs in &recv.return_call_sites {
                                                if !site_has_alloc_bit.get(cs).copied().unwrap_or(false) {
                                                    site.receiver_call_sites.insert(cs);
                                                }
                                            }
                                            if site.has_external_target && !site.external_args_safe {
                                                mark_val_escaped(
                                                    recv,
                                                    &site_has_alloc_bit,
                                                    &mut local_this_escapes,
                                                    &mut local_arg_escape_bits,
                                                    &mut local_escaped_alloc_ids,
                                                    &mut local_escaped_call_sites,
                                                );
                                            }
                                            (
                                                &popped_args[1..],
                                                param_types.get(1..).unwrap_or(&[]),
                                            )
                                        } else {
                                            (&[], &[])
                                        }
                                    } else {
                                        (&popped_args, &param_types)
                                    };
                                for (p_idx, arg_val) in args_slice.iter().enumerate() {
                                    let is_ref = arg_param_types
                                        .get(p_idx)
                                        .is_some_and(|pty| is_ref_type_desc(pty));
                                    if let Some(slot) = site.args.get_mut(p_idx) {
                                        slot.param_bits |= arg_val.param_bits;
                                        slot.has_this |= arg_val.is_this;
                                        slot.alloc_ids |= arg_val.alloc_ids;
                                        slot.is_ref = is_ref;
                                        for &cs in &arg_val.return_call_sites {
                                            if !site_has_alloc_bit.get(cs).copied().unwrap_or(false) {
                                                slot.call_sites.insert(cs);
                                            }
                                        }
                                    } else if !site.targets.is_empty() {
                                        mark_val_escaped(
                                            arg_val,
                                            &site_has_alloc_bit,
                                            &mut local_this_escapes,
                                            &mut local_arg_escape_bits,
                                            &mut local_escaped_alloc_ids,
                                            &mut local_escaped_call_sites,
                                        );
                                    }
                                    if site.has_external_target && !site.external_args_safe {
                                        mark_val_escaped(
                                            arg_val,
                                            &site_has_alloc_bit,
                                            &mut local_this_escapes,
                                            &mut local_arg_escape_bits,
                                            &mut local_escaped_alloc_ids,
                                            &mut local_escaped_call_sites,
                                        );
                                    }
                                }
                            }
                            IndyKind::Unknown => {
                                for (p_idx, arg_val) in popped_args.iter().enumerate() {
                                    let is_ref = param_types
                                        .get(p_idx)
                                        .is_some_and(|pty| is_ref_type_desc(pty));
                                    if let Some(slot) = site.args.get_mut(p_idx) {
                                        slot.param_bits |= arg_val.param_bits;
                                        slot.has_this |= arg_val.is_this;
                                        slot.alloc_ids |= arg_val.alloc_ids;
                                        slot.is_ref = is_ref;
                                        for &cs in &arg_val.return_call_sites {
                                            if !site_has_alloc_bit.get(cs).copied().unwrap_or(false) {
                                                slot.call_sites.insert(cs);
                                            }
                                        }
                                    }
                                    mark_val_escaped(
                                        arg_val,
                                        &site_has_alloc_bit,
                                        &mut local_this_escapes,
                                        &mut local_arg_escape_bits,
                                        &mut local_escaped_alloc_ids,
                                        &mut local_escaped_call_sites,
                                    );
                                }
                            }
                        }
                    }
                    let ret = descriptor_return_type(desc);
                    if ret != "V" {
                        if is_two_slot_type(ret) {
                            state.push2_non_fresh();
                        } else if matches!(kind, IndyKind::Lambda { .. }) {
                            let mut lambda_val = AVal::non_fresh();
                            for arg_val in &popped_args {
                                lambda_val.is_this |= arg_val.is_this;
                                lambda_val.param_bits |= arg_val.param_bits;
                                lambda_val.alloc_ids |= arg_val.alloc_ids;
                                for &cs in &arg_val.return_call_sites {
                                    if !site_has_alloc_bit.get(cs).copied().unwrap_or(false) {
                                        lambda_val.return_call_sites.insert(cs);
                                    }
                                }
                            }
                            state.push1(lambda_val);
                        } else {
                            state.push1(AVal::non_fresh());
                        }
                    }
                }
            }
            OP_NEW => {
                let ty = if let Operand::CpIndex(cp_idx) = instr.operand {
                    match cv.cp.class_name(cp_idx) {
                        Ok(cls) => AType::Class {
                            name: cls.into_owned(),
                            exact: true,
                        },
                        Err(_) => AType::Unknown,
                    }
                } else {
                    AType::Unknown
                };
                state.push1(AVal::fresh_alloc(instr_alloc_bit[idx], ty));
            }
            OP_NEWARRAY => {
                state.pop_n(1);
                let arr_desc = match instr.operand {
                    Operand::NewArray(4) => Some("[Z"),
                    Operand::NewArray(5) => Some("[C"),
                    Operand::NewArray(6) => Some("[F"),
                    Operand::NewArray(7) => Some("[D"),
                    Operand::NewArray(8) => Some("[B"),
                    Operand::NewArray(9) => Some("[S"),
                    Operand::NewArray(10) => Some("[I"),
                    Operand::NewArray(11) => Some("[J"),
                    _ => None,
                };
                let ty = arr_desc.map_or(AType::Unknown, |d| AType::Class {
                    name: d.to_owned(),
                    exact: true,
                });
                state.push1(AVal::fresh_alloc(instr_alloc_bit[idx], ty));
            }
            OP_ANEWARRAY => {
                state.pop_n(1);
                let ty = if let Operand::CpIndex(cp_idx) = instr.operand {
                    match cv.cp.class_name(cp_idx) {
                        Ok(cls) => {
                            let name = if cls.starts_with('[') {
                                format!("[{cls}")
                            } else {
                                format!("[L{cls};")
                            };
                            AType::Class {
                                exact: is_exact_array_descriptor(&name),
                                name,
                            }
                        }
                        Err(_) => AType::Unknown,
                    }
                } else {
                    AType::Unknown
                };
                state.push1(AVal::fresh_alloc(instr_alloc_bit[idx], ty));
            }
            OP_MULTIANEWARRAY => {
                let (dims, ty) = match instr.operand {
                    Operand::MultiANewArray {
                        cp_index,
                        dimensions,
                    } => {
                        let ty = match cv.cp.class_name(cp_index) {
                            Ok(cls) => AType::Class {
                                exact: is_exact_array_descriptor(cls.as_ref()),
                                name: cls.into_owned(),
                            },
                            Err(_) => AType::Unknown,
                        };
                        (dimensions as usize, ty)
                    }
                    _ => (1, AType::Unknown),
                };
                state.pop_n(dims);
                state.push1(AVal::fresh_alloc(instr_alloc_bit[idx], ty));
            }
            OP_ARRAYLENGTH | OP_INSTANCEOF => {
                state.pop_n(1);
                state.push1(AVal::non_fresh());
            }
            OP_CHECKCAST => {
                let mut v = state.pop1();
                if let Operand::CpIndex(cp_idx) = instr.operand {
                    if let Ok(cls) = cv.cp.class_name(cp_idx) {
                        let cls = cls.as_ref();
                        if cls != "java/lang/Object" && v.ty != AType::Null {
                            let keep_narrower = matches!(
                                &v.ty,
                                AType::Class { name, .. } if hierarchy.is_subclass_of(name, cls)
                            );
                            if !keep_narrower {
                                v.ty = AType::from_internal_name(cls, hierarchy);
                            }
                        }
                    }
                }
                state.push1(v);
            }
            OP_ATHROW => {
                let val = state.pop1();
                non_objects_hash_used_allocs |= val.alloc_ids;
                mark_val_escaped(
                    &val,
                    &site_has_alloc_bit,
                    &mut local_this_escapes,
                    &mut local_arg_escape_bits,
                    &mut local_escaped_alloc_ids,
                    &mut local_escaped_call_sites,
                );
                fallthrough = false;
            }
            OP_MONITORENTER => {
                let val = state.pop1();
                non_objects_hash_used_allocs |= val.alloc_ids;
                mark_val_escaped(
                    &val,
                    &site_has_alloc_bit,
                    &mut local_this_escapes,
                    &mut local_arg_escape_bits,
                    &mut local_escaped_alloc_ids,
                    &mut local_escaped_call_sites,
                );
            }
            OP_MONITOREXIT => {
                state.pop_n(1);
            }
            _ => {}
        }

        let newly_escaped = local_escaped_alloc_ids & !prev_escaped_allocs;
        if newly_escaped != 0 {
            for b in 0..MAX_ALLOC_SITE_BITS {
                if (newly_escaped & (1u64 << b)) != 0 {
                    for &load_idx in &aaload_sites_for_bit[b] {
                        if load_idx != idx && !worklist.contains(&load_idx) {
                            worklist.push_back(load_idx);
                        }
                    }
                }
            }
        }

        let mut next_indices = Vec::new();
        if fallthrough && idx + 1 < instrs.len() {
            next_indices.push(idx + 1);
        }
        for (_, target_idx) in decode_branch_targets(instr, &bci_to_idx) {
            next_indices.push(target_idx);
        }
        for next_idx in next_indices {
            let changed = match &mut in_states[next_idx] {
                Some(existing) => existing.join(&state),
                slot @ None => {
                    *slot = Some(state.clone());
                    true
                }
            };
            if changed {
                worklist.push_back(next_idx);
            }
        }
    }

    // Resolve `java/util/Objects` callback sites now that argument types and local varargs arrays
    // have converged across all CFG paths.
    for (site_idx, site) in call_sites.iter_mut().enumerate() {
        let Some(cb_kind) = site.objects_callback else {
            continue;
        };
        let mut target_set = BTreeSet::new();
        let mut is_incomplete = false;
        match cb_kind {
            ObjectsCallbackKind::HashCode => {
                let ty = observed_obj_arg0_ty
                    .get(&site_idx)
                    .cloned()
                    .unwrap_or(AType::Unknown);
                is_incomplete = resolve_objects_callback_type(
                    hierarchy,
                    method_index,
                    concrete_methods,
                    native_method_indices,
                    cha_cache,
                    &ty,
                    "hashCode",
                    "()I",
                    false,
                    &mut target_set,
                );
            }
            ObjectsCallbackKind::ToString => {
                let ty = observed_obj_arg0_ty
                    .get(&site_idx)
                    .cloned()
                    .unwrap_or(AType::Unknown);
                is_incomplete = resolve_objects_callback_type(
                    hierarchy,
                    method_index,
                    concrete_methods,
                    native_method_indices,
                    cha_cache,
                    &ty,
                    "toString",
                    "()Ljava/lang/String;",
                    false,
                    &mut target_set,
                );
            }
            ObjectsCallbackKind::FillInStackTrace => {
                let ty = observed_obj_arg0_ty
                    .get(&site_idx)
                    .cloned()
                    .unwrap_or(AType::Unknown);
                is_incomplete = resolve_fill_in_stack_trace_callback_type(
                    hierarchy,
                    method_index,
                    concrete_methods,
                    native_method_indices,
                    cha_cache,
                    &ty,
                    &mut target_set,
                );
            }
            ObjectsCallbackKind::Equals => {
                let ty = observed_obj_arg0_ty
                    .get(&site_idx)
                    .cloned()
                    .unwrap_or(AType::Unknown);
                is_incomplete = resolve_objects_callback_type(
                    hierarchy,
                    method_index,
                    concrete_methods,
                    native_method_indices,
                    cha_cache,
                    &ty,
                    "equals",
                    "(Ljava/lang/Object;)Z",
                    false,
                    &mut target_set,
                );
            }
            ObjectsCallbackKind::DeepEquals => {
                let ty = observed_obj_arg0_ty
                    .get(&site_idx)
                    .cloned()
                    .unwrap_or(AType::Unknown);
                is_incomplete = resolve_objects_callback_type(
                    hierarchy,
                    method_index,
                    concrete_methods,
                    native_method_indices,
                    cha_cache,
                    &ty,
                    "equals",
                    "(Ljava/lang/Object;)Z",
                    true,
                    &mut target_set,
                );
            }
            ObjectsCallbackKind::HashVarargs => {
                let arr_val = obj_varargs_arrays
                    .get(&site_idx)
                    .cloned()
                    .unwrap_or_else(AVal::non_fresh);
                if arr_val.ty == AType::Null {
                    is_incomplete = false;
                } else if !arr_val.may_be_non_fresh
                    && arr_val.alloc_ids != 0
                    && arr_val.return_call_sites.is_empty()
                    && (non_objects_hash_used_allocs & arr_val.alloc_ids) == 0
                    && (local_escaped_alloc_ids & arr_val.alloc_ids) == 0
                {
                    for b in 0..MAX_ALLOC_SITE_BITS {
                        if (arr_val.alloc_ids & (1u64 << b)) != 0 {
                            let af = &alloc_array_aastores[b];
                            site.receiver_param_bits |= af.param_bits;
                            site.receiver_has_this |= af.has_this;
                            site.receiver_alloc_ids |= af.alloc_ids;
                            site.receiver_call_sites.extend(af.call_sites.iter().copied());

                            let elem_ty = &alloc_array_elem_types[b];
                            if !matches!(elem_ty, AType::Unset) {
                                is_incomplete |= resolve_objects_callback_type(
                                    hierarchy,
                                    method_index,
                                    concrete_methods,
                                    native_method_indices,
                                    cha_cache,
                                    elem_ty,
                                    "hashCode",
                                    "()I",
                                    false,
                                    &mut target_set,
                                );
                            }
                        }
                    }
                } else {
                    match &arr_val.ty {
                        AType::Class { name, .. } if name.starts_with('[') => {
                            if name.starts_with("[[") || is_exact_array_descriptor(name) {
                                is_incomplete = false;
                            } else if let Some(elem) =
                                name.strip_prefix("[L").and_then(|s| s.strip_suffix(';'))
                            {
                                is_incomplete = resolve_objects_callback_class(
                                    hierarchy,
                                    method_index,
                                    concrete_methods,
                                    native_method_indices,
                                    cha_cache,
                                    elem,
                                    false,
                                    "hashCode",
                                    "()I",
                                    &mut target_set,
                                );
                            } else {
                                is_incomplete = true;
                            }
                        }
                        _ => is_incomplete = true,
                    }
                    if is_incomplete {
                        mark_val_escaped(
                            &arr_val,
                            &site_has_alloc_bit,
                            &mut local_this_escapes,
                            &mut local_arg_escape_bits,
                            &mut local_escaped_alloc_ids,
                            &mut local_escaped_call_sites,
                        );
                    }
                }
            }
        }

        let targets: Vec<usize> = target_set.into_iter().collect();
        let instr_idx = call_site_instr_idx[site_idx];
        for &t in &targets {
            all_callees_set.insert(t);
            instr_callees[instr_idx].insert(t);
        }
        site.targets = targets;
        if is_incomplete {
            site.has_external_target = true;
            site.external_args_safe = false;
            local_flags |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
            has_non_field_reads_shared = true;
            has_non_field_writes_shared = true;

            if site.receiver_has_this {
                local_this_escapes = true;
            }
            local_arg_escape_bits |= site.receiver_param_bits;
            local_escaped_alloc_ids |= site.receiver_alloc_ids;
            local_escaped_call_sites.extend(site.receiver_call_sites.iter().copied());
            for arg in &site.args {
                if arg.is_ref {
                    if arg.has_this {
                        local_this_escapes = true;
                    }
                    local_arg_escape_bits |= arg.param_bits;
                    local_escaped_alloc_ids |= arg.alloc_ids;
                    local_escaped_call_sites.extend(arg.call_sites.iter().copied());
                }
            }
            if let Some(extra) = obj_extra_vals.get(&site_idx) {
                if extra.has_this {
                    local_this_escapes = true;
                }
                local_arg_escape_bits |= extra.param_bits;
                local_escaped_alloc_ids |= extra.alloc_ids;
                local_escaped_call_sites.extend(extra.call_sites.iter().copied());
            }
            if cb_kind == ObjectsCallbackKind::HashVarargs {
                if let Some(arr_val) = obj_varargs_arrays.get(&site_idx) {
                    mark_val_escaped(
                        arr_val,
                        &site_has_alloc_bit,
                        &mut local_this_escapes,
                        &mut local_arg_escape_bits,
                        &mut local_escaped_alloc_ids,
                        &mut local_escaped_call_sites,
                    );
                }
            }
        } else {
            site.has_external_target = false;
            site.external_args_safe = true;
        }
    }

    for (_, (cls_const, name_const)) in vh_lookup_sites {
        record_varhandle_lookup_target(
            hierarchy,
            declared_fields,
            &cls_const,
            &name_const,
            varhandle_ineligibility,
        );
    }
    for cls in direct_vh_target_classes {
        varhandle_ineligibility
            .classes
            .extend(collect_ancestors_including_self(hierarchy, &cls));
    }

    // Refine `StringBuilder` / `StringBuffer` call effects now that receiver confinement and
    // `CharSequence` argument types have converged, and mark non-null call sites for exc-sync.
    for site_idx in 0..call_sites.len() {
        let instr_idx = call_site_instr_idx[site_idx];
        if instr_can_call_must_sync[instr_idx]
            && call_site_visited[site_idx]
            && !call_site_recv_may_be_null[site_idx]
        {
            instr_can_call_exc_must_sync[instr_idx] = true;
        }
        let Some(bk) = call_sites[site_idx].builder_kind else {
            continue;
        };
        let is_sb = call_sites[site_idx].is_string_buffer_site;
        let recv_unconfined = builder_unconfined_recv
            .get(&site_idx)
            .copied()
            .unwrap_or(true);
        let escape_slot = |slot: &ArgFlow,
                           local_this_escapes: &mut bool,
                           local_arg_escape_bits: &mut u64,
                           local_escaped_alloc_ids: &mut u64,
                           local_escaped_call_sites: &mut BTreeSet<usize>| {
            if !slot.is_ref {
                return;
            }
            if slot.has_this {
                *local_this_escapes = true;
            }
            *local_arg_escape_bits |= slot.param_bits;
            *local_escaped_alloc_ids |= slot.alloc_ids;
            local_escaped_call_sites.extend(slot.call_sites.iter().copied());
        };
        if let Some(pos) = bk.charseq_arg_pos() {
            let ty = builder_charseq_ty.get(&site_idx);
            let safe_immutable = matches!(
                ty,
                Some(AType::Class { name, .. }) if name == "java/lang/String"
            ) || matches!(ty, Some(AType::Null));
            if !safe_immutable {
                local_flags |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
                has_non_field_reads_shared = true;
                has_non_field_writes_shared = true;
                if let Some(slot) = call_sites[site_idx].args.get(pos) {
                    escape_slot(
                        slot,
                        &mut local_this_escapes,
                        &mut local_arg_escape_bits,
                        &mut local_escaped_alloc_ids,
                        &mut local_escaped_call_sites,
                    );
                }
            }
        }
        if bk == StringBuilderMethodKind::UnknownOrUnsafe {
            local_flags |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
            has_non_field_reads_shared = true;
            has_non_field_writes_shared = true;
            if is_sb {
                local_flags |= FLAG_HAS_SYNC;
            }
            for slot in &call_sites[site_idx].args {
                escape_slot(
                    slot,
                    &mut local_this_escapes,
                    &mut local_arg_escape_bits,
                    &mut local_escaped_alloc_ids,
                    &mut local_escaped_call_sites,
                );
            }
        } else if bk == StringBuilderMethodKind::CompareOtherBuilder {
            local_flags |= FLAG_READS_SHARED;
            has_non_field_reads_shared = true;
            if is_sb {
                local_flags |= FLAG_HAS_SYNC;
            }
        }
        if recv_unconfined && !bk.is_ctor() {
            local_flags |= FLAG_READS_SHARED;
            has_non_field_reads_shared = true;
            if bk.is_mutator() {
                local_flags |= FLAG_WRITES_SHARED;
                has_non_field_writes_shared = true;
            }
            if is_sb {
                local_flags |= FLAG_HAS_SYNC;
            }
        }
    }

    let fresh_array_aastores: Vec<(u64, ArgFlow)> = alloc_array_aastores
        .into_iter()
        .enumerate()
        .filter(|(_, af)| {
            af.param_bits != 0 || af.has_this || af.alloc_ids != 0 || !af.call_sites.is_empty()
        })
        .map(|(b, af)| (1u64 << b, af))
        .collect();

    let total_params = descriptor_param_count(&descriptor).min(64);
    let full_mask_limit = if total_params == 64 {
        u64::MAX
    } else {
        (1u64 << total_params) - 1
    };
    let local_arg_escape_bits = local_arg_escape_bits & full_mask_limit;
    let local_returned_param_bits = local_returned_param_bits & full_mask_limit;

    let param_count = total_params.min(8);
    let mask_limit = if param_count == 8 {
        0xFFu8
    } else {
        (1u8 << param_count) - 1
    };
    let local_arg_escape_mask = u16::from((local_arg_escape_bits as u8) & mask_limit) << 6;

    let ir = MethodAnalysisIR {
        id,
        local_flags,
        local_this_escapes,
        local_arg_escape_mask,
        local_arg_escape_bits,
        local_escaped_alloc_ids,
        local_escaped_call_sites,
        returns_ref,
        has_areturn,
        returns_non_fresh,
        returned_alloc_ids,
        local_returned_param_bits,
        local_returns_this,
        return_call_sites,
        call_sites,
        all_callees: all_callees_set.into_iter().collect(),
        has_non_field_reads_shared,
        has_non_field_writes_shared,
        fresh_array_write_allocs,
        fresh_array_read_allocs,
        fresh_builder_mutated_allocs,
        fresh_builder_read_allocs,
        fresh_string_buffer_sync_allocs,
        fresh_array_aastores,
        field_reads,
        field_writes,
        init_this_putfields,
        init_non_this_putfields,
        backward_edges,
        cfg_normal_succs,
        cfg_exc_succs,
        instr_has_local_sync,
        instr_can_call_must_sync,
        instr_can_call_exc_must_sync,
        instr_may_exit_exc_uncaught,
        instr_is_normal_return,
        instr_callees,
        is_synchronized,
        is_native,
        is_abstract,
        is_overridable,
    };

    Ok(ir)
}

/// Computes Tarjan SCCs over directed graph `adj[0..n]`.
/// Returned SCCs are in reverse topological order (callees before callers).
fn tarjan_sccs(adj: &[Vec<usize>]) -> Vec<Vec<usize>> {
    struct Frame {
        u: usize,
        edge_pos: usize,
    }

    let n = adj.len();
    let mut index_counter = 0usize;
    let mut indices = vec![None; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack = Vec::new();
    let mut call_stack = Vec::new();
    let mut sccs = Vec::new();

    for start in 0..n {
        if indices[start].is_some() {
            continue;
        }
        indices[start] = Some(index_counter);
        lowlink[start] = index_counter;
        index_counter += 1;
        on_stack[start] = true;
        tarjan_stack.push(start);
        call_stack.push(Frame {
            u: start,
            edge_pos: 0,
        });

        while let Some(frame) = call_stack.last_mut() {
            let u = frame.u;
            if frame.edge_pos < adj[u].len() {
                let v = adj[u][frame.edge_pos];
                frame.edge_pos += 1;
                if indices[v].is_none() {
                    indices[v] = Some(index_counter);
                    lowlink[v] = index_counter;
                    index_counter += 1;
                    on_stack[v] = true;
                    tarjan_stack.push(v);
                    call_stack.push(Frame { u: v, edge_pos: 0 });
                } else if on_stack[v] {
                    if let Some(v_idx) = indices[v] {
                        lowlink[u] = lowlink[u].min(v_idx);
                    }
                }
            } else {
                let finished_u = u;
                call_stack.pop();
                if let Some(parent) = call_stack.last() {
                    lowlink[parent.u] = lowlink[parent.u].min(lowlink[finished_u]);
                }
                if Some(lowlink[finished_u]) == indices[finished_u] {
                    let mut scc = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        scc.push(w);
                        if w == finished_u {
                            break;
                        }
                    }
                    sccs.push(scc);
                }
            }
        }
    }

    sccs
}

/// Computes whole-classpath CHA summaries and effectively-final fields.
pub fn compute_classpath_summary(
    classes: &[ClassView<'_>],
    classpath_fingerprint: [u8; 32],
) -> Result<ClasspathSummary> {
    let hierarchy = build_hierarchy(classes);

    // Deduplicate classes (first class on classpath wins) and index fields/methods.
    let mut seen_classes = BTreeSet::new();
    let mut declared_fields: BTreeMap<FieldId, u16> = BTreeMap::new();
    let mut method_entries: Vec<(&ClassView<'_>, &MethodView<'_>, MethodId)> = Vec::new();
    let mut concrete_methods = BTreeSet::new();
    let mut varhandle_ineligibility = VarHandleIneligibility::default();
    let mut ineligible_all_fields_classes = BTreeSet::new();

    for cv in classes {
        let cname = cv.this_class.as_ref().to_owned();
        if !seen_classes.insert(cname.clone()) {
            continue;
        }
        for f in &cv.fields {
            let fdesc = f.descriptor.as_ref();
            if fdesc.contains("Ljava/lang/invoke/VarHandle;")
                || fdesc.contains("Ljava/util/concurrent/atomic/AtomicReferenceFieldUpdater;")
                || fdesc.contains("Ljava/util/concurrent/atomic/AtomicIntegerFieldUpdater;")
                || fdesc.contains("Ljava/util/concurrent/atomic/AtomicLongFieldUpdater;")
            {
                varhandle_ineligibility.classes.insert(cname.clone());
            }
            declared_fields.insert(
                FieldId {
                    owner: cname.clone(),
                    name: f.name.as_ref().to_owned(),
                    descriptor: fdesc.to_owned(),
                },
                f.access_flags,
            );
        }
        for m in &cv.methods {
            let mid = MethodId {
                class_name: cname.clone(),
                method_name: m.name.as_ref().to_owned(),
                descriptor: m.descriptor.as_ref().to_owned(),
            };
            if (m.access_flags & ACC_ABSTRACT) == 0 {
                concrete_methods.insert(mid.clone());
            }
            method_entries.push((cv, m, mid));
        }
    }

    // Sort methods deterministically by (class_name, method_name, descriptor).
    method_entries.sort_by(|a, b| a.2.cmp(&b.2));
    let mut method_index = BTreeMap::new();
    let mut native_method_indices = BTreeSet::new();
    for (idx, (_, m, mid)) in method_entries.iter().enumerate() {
        method_index.insert(mid.clone(), idx);
        if (m.access_flags & ACC_NATIVE) != 0 {
            native_method_indices.insert(idx);
        }
    }

    // Decode instructions once per method.
    let mut decoded_methods: Vec<Vec<Instruction>> = Vec::with_capacity(method_entries.len());
    for (_, m, _) in &method_entries {
        let instrs = match &m.code {
            Some(code) => code.decode_instructions()?,
            None => Vec::new(),
        };
        decoded_methods.push(instrs);
    }

    // Pass 1: Simulate all methods once with empty effectively-final fields to collect the call graph,
    // CallArgFlow, PUTFIELD/PUTSTATIC write sites, and initial escape metadata.
    let empty_ef = BTreeMap::new();
    let mut cha_cache: ChaTargetCache = BTreeMap::new();
    let mut method_irs = Vec::with_capacity(method_entries.len());
    for (m_idx, (cv, m, _)) in method_entries.iter().enumerate() {
        let max_locals = m.code.as_ref().map_or(1, |c| c.max_locals as usize);
        let ir = simulate_method_body(
            cv,
            m,
            &decoded_methods[m_idx],
            max_locals,
            &hierarchy,
            &declared_fields,
            &empty_ef,
            &method_index,
            &concrete_methods,
            &native_method_indices,
            &mut cha_cache,
            &mut varhandle_ineligibility,
            &mut ineligible_all_fields_classes,
        )?;
        method_irs.push(ir);
    }

    let mut field_writes: BTreeMap<FieldId, FieldWriteStats> = BTreeMap::new();
    for fid_ref in declared_fields.keys() {
        field_writes.insert(fid_ref.clone(), FieldWriteStats::default());
    }
    for ir in &method_irs {
        for (fid, is_static_op) in &ir.field_writes {
            let stats = field_writes.entry(fid.clone()).or_default();
            if *is_static_op && ir.id.method_name == "<clinit>" && ir.id.class_name == fid.owner {
                stats.written_in_own_clinit = true;
            } else if !*is_static_op
                && ir.id.method_name == "<init>"
                && ir.id.class_name == fid.owner
            {
                // Instance writes inside own `<init>` are validated below via receiver checks.
            } else {
                stats.written_outside = true;
            }
        }
        for fid in &ir.init_this_putfields {
            field_writes.entry(fid.clone()).or_default().written_in_own_init = true;
        }
        for fid in &ir.init_non_this_putfields {
            field_writes.entry(fid.clone()).or_default().written_outside = true;
        }
    }

    // Build Tarjan SCCs once over the call graph (reverse topological order: callees before callers).
    let n = method_irs.len();
    let adj: Vec<Vec<usize>> = method_irs.iter().map(|ir| ir.all_callees.clone()).collect();
    let sccs = tarjan_sccs(&adj);

    // Converge `returned_param_bits` and `returns_this` bottom-up across SCCs so call-site
    // escape propagation knows which arguments (and `this`) flow back through return values.
    let mut returned_param_bits: Vec<u64> = method_irs
        .iter()
        .map(|ir| ir.local_returned_param_bits)
        .collect();
    let mut returns_this: Vec<bool> = method_irs.iter().map(|ir| ir.local_returns_this).collect();
    let mut returned_alloc_ids: Vec<u64> =
        method_irs.iter().map(|ir| ir.returned_alloc_ids).collect();
    let mut returned_call_sites: Vec<BTreeSet<usize>> = method_irs
        .iter()
        .map(|ir| ir.return_call_sites.clone())
        .collect();

    for scc in &sccs {
        loop {
            let mut changed = false;
            for &u in scc {
                let ir = &method_irs[u];
                if !ir.returns_ref || !ir.has_areturn {
                    continue;
                }
                let old_params = returned_param_bits[u];
                let old_this = returns_this[u];
                let old_allocs = returned_alloc_ids[u];
                let old_sites_len = returned_call_sites[u].len();

                let mut new_params = old_params;
                let mut new_this = old_this;
                let mut new_allocs = old_allocs;
                let mut new_sites = returned_call_sites[u].clone();

                for site in &ir.call_sites {
                    if site.is_object_method_indy {
                        continue;
                    }
                    let site_returned = site
                        .return_alloc_bit
                        .is_some_and(|b| (new_allocs & b) != 0)
                        || new_sites.contains(&site.site_idx);
                    if !site_returned {
                        continue;
                    }
                    if site.has_external_target {
                        for arg in &site.args {
                            if arg.is_ref {
                                new_params |= arg.param_bits;
                                new_this |= arg.has_this;
                                new_allocs |= arg.alloc_ids;
                                new_sites.extend(arg.call_sites.iter().copied());
                            }
                        }
                        if external_call_may_return_receiver(
                            &site.owner,
                            &site.name,
                            &site.desc,
                            site.external_args_safe,
                        ) {
                            new_params |= site.receiver_param_bits;
                            new_this |= site.receiver_has_this;
                            new_allocs |= site.receiver_alloc_ids;
                            new_sites.extend(site.receiver_call_sites.iter().copied());
                        }
                    }
                    for &v in &site.targets {
                        let v_ret_params = returned_param_bits[v];
                        for (j, arg) in site.args.iter().enumerate() {
                            if j < 64 && (v_ret_params & (1u64 << j)) != 0 {
                                new_params |= arg.param_bits;
                                new_this |= arg.has_this;
                                new_allocs |= arg.alloc_ids;
                                new_sites.extend(arg.call_sites.iter().copied());
                            }
                        }
                        if returns_this[v] {
                            new_params |= site.receiver_param_bits;
                            new_this |= site.receiver_has_this;
                            new_allocs |= site.receiver_alloc_ids;
                            new_sites.extend(site.receiver_call_sites.iter().copied());
                        }
                    }
                }

                let total_params = descriptor_param_count(&ir.id.descriptor).min(64);
                let full_mask_limit = if total_params == 64 {
                    u64::MAX
                } else {
                    (1u64 << total_params) - 1
                };
                new_params &= full_mask_limit;

                if new_params != old_params
                    || new_this != old_this
                    || new_allocs != old_allocs
                    || new_sites.len() != old_sites_len
                {
                    returned_param_bits[u] = new_params;
                    returns_this[u] = new_this;
                    returned_alloc_ids[u] = new_allocs;
                    returned_call_sites[u] = new_sites;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    let mut flags: Vec<u16> = method_irs
        .iter()
        .map(|ir| {
            (ir.local_flags | ir.local_arg_escape_mask)
                & !(FLAG_RESERVED | FLAG_HAS_YIELD_FREE_LOOP | FLAG_RETURNS_FRESH)
        })
        .collect();
    let mut arg_escape_bits: Vec<u64> = method_irs
        .iter()
        .map(|ir| ir.local_arg_escape_bits)
        .collect();
    let mut this_escapes: Vec<bool> = method_irs.iter().map(|ir| ir.local_this_escapes).collect();
    let mut escaped_alloc_ids: Vec<u64> = method_irs
        .iter()
        .map(|ir| ir.local_escaped_alloc_ids)
        .collect();
    let mut escaped_call_sites: Vec<BTreeSet<usize>> = method_irs
        .iter()
        .map(|ir| ir.local_escaped_call_sites.clone())
        .collect();

    let run_base_and_escape_scc = |sccs: &[Vec<usize>],
                                   method_irs: &[MethodAnalysisIR],
                                   returned_param_bits: &[u64],
                                   returns_this: &[bool],
                                   flags: &mut [u16],
                                   arg_escape_bits: &mut [u64],
                                   this_escapes: &mut [bool],
                                   escaped_alloc_ids: &mut [u64],
                                   escaped_call_sites: &mut [BTreeSet<usize>]| {
        for scc in sccs {
            loop {
                let mut changed = false;
                for &u in scc {
                    let ir = &method_irs[u];
                    let old_flags = flags[u];
                    let old_arg_bits = arg_escape_bits[u];
                    let old_this = this_escapes[u];
                    let old_allocs = escaped_alloc_ids[u];
                    let old_sites_len = escaped_call_sites[u].len();

                    let mut new_flags = ir.local_flags & !(FLAG_HAS_YIELD_FREE_LOOP | FLAG_RETURNS_FRESH);
                    for &v in &ir.all_callees {
                        new_flags |= flags[v] & PROPAGATED_BASE_FLAGS;
                    }

                    let mut arg_bits = ir.local_arg_escape_bits;
                    let mut new_this = ir.local_this_escapes;
                    let mut new_allocs = escaped_alloc_ids[u];
                    let mut new_sites = escaped_call_sites[u].clone();

                    for site in &ir.call_sites {
                        for &v in &site.targets {
                            let callee_arg_bits = arg_escape_bits[v];
                            for (j, arg) in site.args.iter().enumerate() {
                                if j < 64 && (callee_arg_bits & (1u64 << j)) != 0 {
                                    arg_bits |= arg.param_bits;
                                    if arg.has_this {
                                        new_this = true;
                                    }
                                    new_allocs |= arg.alloc_ids;
                                    new_sites.extend(arg.call_sites.iter().copied());
                                }
                            }
                            if this_escapes[v] {
                                arg_bits |= site.receiver_param_bits;
                                if site.receiver_has_this {
                                    new_this = true;
                                }
                                new_allocs |= site.receiver_alloc_ids;
                                new_sites.extend(site.receiver_call_sites.iter().copied());
                            }
                        }

                        if !site.is_object_method_indy {
                            let site_escaped = site
                                .return_alloc_bit
                                .is_some_and(|b| (new_allocs & b) != 0)
                                || new_sites.contains(&site.site_idx);
                            if site_escaped {
                                if site.has_external_target {
                                    for arg in &site.args {
                                        if arg.is_ref {
                                            arg_bits |= arg.param_bits;
                                            if arg.has_this {
                                                new_this = true;
                                            }
                                            new_allocs |= arg.alloc_ids;
                                            new_sites.extend(arg.call_sites.iter().copied());
                                        }
                                    }
                                    if external_call_may_return_receiver(
                                        &site.owner,
                                        &site.name,
                                        &site.desc,
                                        site.external_args_safe,
                                    ) {
                                        arg_bits |= site.receiver_param_bits;
                                        if site.receiver_has_this {
                                            new_this = true;
                                        }
                                        new_allocs |= site.receiver_alloc_ids;
                                        new_sites.extend(site.receiver_call_sites.iter().copied());
                                    }
                                }
                                for &v in &site.targets {
                                    let v_ret_params = returned_param_bits[v];
                                    for (j, arg) in site.args.iter().enumerate() {
                                        if j < 64 && (v_ret_params & (1u64 << j)) != 0 {
                                            arg_bits |= arg.param_bits;
                                            if arg.has_this {
                                                new_this = true;
                                            }
                                            new_allocs |= arg.alloc_ids;
                                            new_sites.extend(arg.call_sites.iter().copied());
                                        }
                                    }
                                    if returns_this[v] {
                                        arg_bits |= site.receiver_param_bits;
                                        if site.receiver_has_this {
                                            new_this = true;
                                        }
                                        new_allocs |= site.receiver_alloc_ids;
                                        new_sites.extend(site.receiver_call_sites.iter().copied());
                                    }
                                }
                            }
                        }
                    }

                    for (arr_bit, elem_af) in &ir.fresh_array_aastores {
                        if ((new_allocs | returned_alloc_ids[u]) & *arr_bit) != 0 {
                            arg_bits |= elem_af.param_bits;
                            if elem_af.has_this {
                                new_this = true;
                            }
                            new_allocs |= elem_af.alloc_ids;
                            new_sites.extend(elem_af.call_sites.iter().copied());
                        }
                    }

                    let total_params = descriptor_param_count(&ir.id.descriptor).min(64);
                    let full_mask_limit = if total_params == 64 {
                        u64::MAX
                    } else {
                        (1u64 << total_params) - 1
                    };
                    arg_bits &= full_mask_limit;

                    let param_count = total_params.min(8);
                    let mask_limit = if param_count == 8 {
                        0xFFu8
                    } else {
                        (1u8 << param_count) - 1
                    };
                    new_flags |= u16::from((arg_bits as u8) & mask_limit) << 6;
                    new_flags &= !FLAG_RESERVED;

                    if new_flags != old_flags
                        || arg_bits != old_arg_bits
                        || new_this != old_this
                        || new_allocs != old_allocs
                        || new_sites.len() != old_sites_len
                    {
                        flags[u] = new_flags;
                        arg_escape_bits[u] = arg_bits;
                        this_escapes[u] = new_this;
                        escaped_alloc_ids[u] = new_allocs;
                        escaped_call_sites[u] = new_sites;
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
        }
    };

    // Pass 2a: Converge interprocedural `this_escapes` and `ARG_ESCAPE_MASK` BEFORE building `ef_fields_map`.
    run_base_and_escape_scc(
        &sccs,
        &method_irs,
        &returned_param_bits,
        &returns_this,
        &mut flags,
        &mut arg_escape_bits,
        &mut this_escapes,
        &mut escaped_alloc_ids,
        &mut escaped_call_sites,
    );

    let mut class_init_this_escapes: BTreeMap<String, bool> = BTreeMap::new();
    for (u, ir) in method_irs.iter().enumerate() {
        if ir.id.method_name == "<init>" {
            let entry = class_init_this_escapes
                .entry(ir.id.class_name.clone())
                .or_insert(false);
            if this_escapes[u] {
                *entry = true;
            }
        }
    }

    // Pass 2b: Build effectively-final field map using converged interprocedural `<init>` `this` escapes.
    let mut ef_fields_map: BTreeMap<FieldId, u8> = BTreeMap::new();
    for (fid, &access_flags) in &declared_fields {
        if (access_flags & ACC_VOLATILE) != 0 {
            continue;
        }
        if ineligible_all_fields_classes.contains(&fid.owner) {
            continue;
        }
        if (access_flags & ACC_FINAL) == 0
            && (varhandle_ineligibility.all_non_final
                || varhandle_ineligibility.classes.contains(&fid.owner)
                || varhandle_ineligibility.field_names.contains(&fid.name)
                || varhandle_ineligibility
                    .fields
                    .contains(&(fid.owner.clone(), fid.name.clone())))
        {
            continue;
        }
        let stats = field_writes.get(fid);
        let written_outside = stats.map_or(false, |s| s.written_outside);
        if written_outside {
            continue;
        }
        if (access_flags & ACC_STATIC) != 0 {
            let written_in_clinit = stats.map_or(false, |s| s.written_in_own_clinit);
            if written_in_clinit || (access_flags & ACC_FINAL) != 0 {
                ef_fields_map.insert(fid.clone(), EF_STATIC_CLINIT_ONLY);
            }
        } else {
            let written_in_init = stats.map_or(false, |s| s.written_in_own_init);
            let this_escaped = class_init_this_escapes
                .get(&fid.owner)
                .copied()
                .unwrap_or(false);
            if (written_in_init || (access_flags & ACC_FINAL) != 0) && !this_escaped {
                ef_fields_map.insert(fid.clone(), EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED);
            }
        }
    }

    // Recompute local `FLAG_READS_SHARED` / `FLAG_WRITES_SHARED` from converged `ef_fields_map`
    // and whether confined fresh arrays / string builders subsequently escaped.
    for (u, ir) in method_irs.iter_mut().enumerate() {
        let mut updated_local = ir.local_flags & !(FLAG_READS_SHARED | FLAG_WRITES_SHARED);
        let escaped_or_ret = escaped_alloc_ids[u] | returned_alloc_ids[u];
        let has_escaped_fresh_array_write = (escaped_or_ret & ir.fresh_array_write_allocs) != 0;
        let has_escaped_fresh_array_read = (escaped_or_ret & ir.fresh_array_read_allocs) != 0;
        let has_escaped_builder_write = (escaped_or_ret & ir.fresh_builder_mutated_allocs) != 0;
        let has_escaped_builder_read = (escaped_or_ret & ir.fresh_builder_read_allocs) != 0;
        if ir.has_non_field_reads_shared
            || has_escaped_fresh_array_read
            || has_escaped_builder_write
            || has_escaped_builder_read
            || ir.field_reads.iter().any(|fid| !ef_fields_map.contains_key(fid))
        {
            updated_local |= FLAG_READS_SHARED;
        }
        let has_unsafe_write = ir.field_writes.iter().any(|(fid, is_static_op)| {
            let is_safe_ef_write = match ef_fields_map.get(fid) {
                Some(&ef_flag) if (ef_flag & EF_STATIC_CLINIT_ONLY) != 0 => {
                    *is_static_op && ir.id.method_name == "<clinit>" && ir.id.class_name == fid.owner
                }
                Some(&ef_flag) if (ef_flag & EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED) != 0 => {
                    !*is_static_op && ir.id.method_name == "<init>" && ir.id.class_name == fid.owner
                }
                _ => false,
            };
            !is_safe_ef_write
        });
        if ir.has_non_field_writes_shared
            || has_unsafe_write
            || has_escaped_fresh_array_write
            || has_escaped_builder_write
        {
            updated_local |= FLAG_WRITES_SHARED;
        }
        if (escaped_or_ret & ir.fresh_string_buffer_sync_allocs) != 0 {
            updated_local |= FLAG_HAS_SYNC;
        }
        ir.local_flags = updated_local;
    }

    // Pass 3 (Stratified SCC Fixed-Point):
    // Phase 3a: Converge monotone base flags, `ARG_ESCAPE_MASK`, `this_escapes`, and `escaped_alloc_ids`.
    for (u, ir) in method_irs.iter().enumerate() {
        flags[u] = (ir.local_flags | ir.local_arg_escape_mask)
            & !(FLAG_RESERVED | FLAG_HAS_YIELD_FREE_LOOP | FLAG_RETURNS_FRESH);
    }
    run_base_and_escape_scc(
        &sccs,
        &method_irs,
        &returned_param_bits,
        &returns_this,
        &mut flags,
        &mut arg_escape_bits,
        &mut this_escapes,
        &mut escaped_alloc_ids,
        &mut escaped_call_sites,
    );

    // Phase 3b: Compute normal-return `FLAG_MUST_SYNC` and exceptional-exit `must_sync_exc`
    // bottom-up across SCCs, evaluate sync-avoiding backward loops using edge-specific sync
    // barriers, and propagate `FLAG_HAS_YIELD_FREE_LOOP` monotonically.
    let mut must_sync_exc = vec![false; n];
    for scc in &sccs {
        loop {
            let mut changed = false;
            for &u in scc {
                if !must_sync_exc[u]
                    && method_must_sync_on_all_exc_exits(
                        &method_irs[u],
                        flags[u],
                        &flags,
                        &must_sync_exc,
                    )
                {
                    must_sync_exc[u] = true;
                    changed = true;
                }
                if (flags[u] & FLAG_MUST_SYNC) == 0
                    && method_must_sync_on_all_normal_returns(
                        &method_irs[u],
                        &flags,
                        &must_sync_exc,
                    )
                {
                    flags[u] |= FLAG_MUST_SYNC;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }
    for (u, ir) in method_irs.iter().enumerate() {
        let has_own_yield_free_loop = ir.backward_edges.iter().any(|&(target_idx, back_idx)| {
            has_sync_free_path(ir, target_idx, back_idx, &flags, &must_sync_exc)
        });
        if has_own_yield_free_loop {
            flags[u] |= FLAG_HAS_YIELD_FREE_LOOP;
        }
    }
    for f in &mut flags {
        *f &= !FLAG_MUST_SYNC;
    }
    for scc in &sccs {
        loop {
            let mut changed = false;
            for &u in scc {
                if (flags[u] & FLAG_HAS_YIELD_FREE_LOOP) != 0 {
                    continue;
                }
                if method_irs[u]
                    .all_callees
                    .iter()
                    .any(|&v| (flags[v] & FLAG_HAS_YIELD_FREE_LOOP) != 0)
                {
                    flags[u] |= FLAG_HAS_YIELD_FREE_LOOP;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    // Phase 3c: Using converged `escaped_alloc_ids`, propagate `FLAG_RETURNS_FRESH` bottom-up across SCCs.
    for scc in &sccs {
        loop {
            let mut changed = false;
            for &u in scc {
                if (flags[u] & FLAG_RETURNS_FRESH) != 0 {
                    continue;
                }
                let ir = &method_irs[u];
                if ir.returns_ref
                    && ir.has_areturn
                    && !ir.returns_non_fresh
                    && (returned_alloc_ids[u] & escaped_alloc_ids[u]) == 0
                {
                    let all_return_calls_fresh = returned_call_sites[u].iter().all(|&site_idx| {
                        let site = &ir.call_sites[site_idx];
                        !site.has_external_target
                            && !site.targets.is_empty()
                            && site
                                .targets
                                .iter()
                                .all(|&v| (flags[v] & FLAG_RETURNS_FRESH) != 0)
                    });
                    if all_return_calls_fresh {
                        flags[u] |= FLAG_RETURNS_FRESH;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }

    // Post-Pass-3 (CS-01): Fold polymorphic CHA override effects onto overridable/abstract methods.
    let mut folded_flags = flags.clone();
    for (u, ir) in method_irs.iter().enumerate() {
        if ir.is_overridable {
            let (targets, fanout_exceeded, has_external_candidate) = resolve_virtual_cached(
                &hierarchy,
                &method_index,
                &concrete_methods,
                &mut cha_cache,
                &ir.id.class_name,
                &ir.id.method_name,
                &ir.id.descriptor,
            );
            for &v in &targets {
                folded_flags[u] |= flags[v] & (PROPAGATED_METHOD_FLAGS | FLAG_ARG_ESCAPE_MASK);
            }
            if fanout_exceeded || has_external_candidate {
                folded_flags[u] |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
            }
            folded_flags[u] &= !FLAG_RETURNS_FRESH;
        }
        if ir.is_abstract {
            folded_flags[u] |= FLAG_READS_SHARED | FLAG_WRITES_SHARED;
            folded_flags[u] &= !FLAG_RETURNS_FRESH;
        }
    }

    let mut methods = Vec::with_capacity(n);
    for (u, ir) in method_irs.into_iter().enumerate() {
        methods.push(MethodSummaryEntry {
            class_name: ir.id.class_name,
            method_name: ir.id.method_name,
            descriptor: ir.id.descriptor,
            flags: folded_flags[u] & !FLAG_RESERVED,
        });
    }

    let effectively_final_fields = ef_fields_map
        .into_iter()
        .map(|(fid, ef_flags)| EffectivelyFinalField {
            owner: fid.owner,
            name: fid.name,
            descriptor: fid.descriptor,
            ef_flags,
        })
        .collect();

    Ok(ClasspathSummary {
        version: SUMMARY_VERSION,
        classpath_fingerprint,
        methods,
        effectively_final_fields,
    })
}

fn write_len_prefixed_str(out: &mut Vec<u8>, s: &str, label: &str) -> Result<()> {
    let len = u16::try_from(s.len())
        .with_context(|| format!("{label} exceeds u16::MAX bytes ({})", s.len()))?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

/// Serializes a [`ClasspathSummary`] into the exact big-endian binary contract (`RWCSUM01`).
pub fn write_summary_bin(summary: &ClasspathSummary) -> Result<Vec<u8>> {
    if summary.version != SUMMARY_VERSION {
        bail!(
            "unsupported summary version {} (expected {})",
            summary.version,
            SUMMARY_VERSION
        );
    }

    let mut method_order: Vec<usize> = (0..summary.methods.len()).collect();
    method_order.sort_by(|&a, &b| {
        let ma = &summary.methods[a];
        let mb = &summary.methods[b];
        (&ma.class_name, &ma.method_name, &ma.descriptor).cmp(&(
            &mb.class_name,
            &mb.method_name,
            &mb.descriptor,
        ))
    });

    let mut ef_order: Vec<usize> = (0..summary.effectively_final_fields.len()).collect();
    ef_order.sort_by(|&a, &b| {
        let fa = &summary.effectively_final_fields[a];
        let fb = &summary.effectively_final_fields[b];
        (&fa.owner, &fa.name, &fa.descriptor).cmp(&(&fb.owner, &fb.name, &fb.descriptor))
    });

    let method_count = u32::try_from(method_order.len())
        .context("method summary count exceeds u32::MAX")?;
    let ef_count = u32::try_from(ef_order.len())
        .context("effectively-final field count exceeds u32::MAX")?;

    let mut out = Vec::with_capacity(
        8 + 4 + 32 + 4 + method_order.len() * 24 + 4 + ef_order.len() * 20,
    );
    out.extend_from_slice(SUMMARY_MAGIC);
    out.extend_from_slice(&SUMMARY_VERSION.to_be_bytes());
    out.extend_from_slice(&summary.classpath_fingerprint);
    out.extend_from_slice(&method_count.to_be_bytes());

    for idx in method_order {
        let m = &summary.methods[idx];
        write_len_prefixed_str(&mut out, &m.class_name, "class_name")?;
        write_len_prefixed_str(&mut out, &m.method_name, "method_name")?;
        write_len_prefixed_str(&mut out, &m.descriptor, "descriptor")?;
        let masked_flags = m.flags & !FLAG_RESERVED;
        out.extend_from_slice(&masked_flags.to_be_bytes());
    }

    out.extend_from_slice(&ef_count.to_be_bytes());
    for idx in ef_order {
        let f = &summary.effectively_final_fields[idx];
        write_len_prefixed_str(&mut out, &f.owner, "field owner")?;
        write_len_prefixed_str(&mut out, &f.name, "field name")?;
        write_len_prefixed_str(&mut out, &f.descriptor, "field descriptor")?;
        out.push(f.ef_flags);
    }

    Ok(out)
}

struct BinReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| anyhow::anyhow!("binary offset overflow"))?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or_else(|| anyhow::anyhow!("truncated summary binary at offset {}", self.pos))?;
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self) -> Result<u32> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_len_prefixed_str(&mut self, label: &str) -> Result<String> {
        let len = usize::from(self.read_u16()?);
        let raw = self.read_bytes(len)?;
        let s = std::str::from_utf8(raw)
            .with_context(|| format!("invalid UTF-8 in {label} at offset {}", self.pos - len))?;
        Ok(s.to_owned())
    }
}

/// Deserializes a [`ClasspathSummary`] from the exact binary contract (`RWCSUM01`).
pub fn read_summary_bin(data: &[u8]) -> Result<ClasspathSummary> {
    let mut r = BinReader::new(data);
    let magic = r.read_bytes(8)?;
    if magic != SUMMARY_MAGIC {
        bail!(
            "invalid summary magic {:?} (expected {:?})",
            magic,
            SUMMARY_MAGIC
        );
    }
    let version = r.read_u32()?;
    if version != SUMMARY_VERSION {
        bail!(
            "unsupported summary version {version} (expected {SUMMARY_VERSION})"
        );
    }

    let fp_slice = r.read_bytes(32)?;
    let mut classpath_fingerprint = [0u8; 32];
    classpath_fingerprint.copy_from_slice(fp_slice);

    let method_count = r.read_u32()? as usize;
    let mut methods = Vec::with_capacity(method_count.min(r.remaining() / 8));
    for _ in 0..method_count {
        let class_name = r.read_len_prefixed_str("class_name")?;
        let method_name = r.read_len_prefixed_str("method_name")?;
        let descriptor = r.read_len_prefixed_str("descriptor")?;
        let flags = r.read_u16()? & !FLAG_RESERVED;
        methods.push(MethodSummaryEntry {
            class_name,
            method_name,
            descriptor,
            flags,
        });
    }

    let ef_count = r.read_u32()? as usize;
    let mut effectively_final_fields = Vec::with_capacity(ef_count.min(r.remaining() / 7));
    for _ in 0..ef_count {
        let owner = r.read_len_prefixed_str("field owner")?;
        let name = r.read_len_prefixed_str("field name")?;
        let descriptor = r.read_len_prefixed_str("field descriptor")?;
        let ef_flags = r.read_u8()?;
        effectively_final_fields.push(EffectivelyFinalField {
            owner,
            name,
            descriptor,
            ef_flags,
        });
    }

    if r.remaining() != 0 {
        bail!(
            "trailing {} bytes in class summary binary",
            r.remaining()
        );
    }

    Ok(ClasspathSummary {
        version,
        classpath_fingerprint,
        methods,
        effectively_final_fields,
    })
}

/// Serializes and writes a [`ClasspathSummary`] to `path` atomically.
pub fn write_summary_file(summary: &ClasspathSummary, path: &Path) -> Result<()> {
    let bytes = write_summary_bin(summary)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create summary directory {}", parent.display())
            })?;
        }
    }
    let tmp_path = PathBuf::from(format!("{}.tmp.{}", path.display(), std::process::id()));
    fs::write(&tmp_path, &bytes)
        .with_context(|| format!("failed to write temporary summary {}", tmp_path.display()))?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to rename {} to {}",
                tmp_path.display(),
                path.display()
            )
        });
    }
    Ok(())
}

/// Reads and deserializes a [`ClasspathSummary`] from `path`.
pub fn read_summary_file(path: &Path) -> Result<ClasspathSummary> {
    let data = fs::read(path)
        .with_context(|| format!("failed to read class summary file {}", path.display()))?;
    read_summary_bin(&data)
}

/// Loads a cached [`ClasspathSummary`] if valid for `entries`'s fingerprint,
/// or scans the classpath once, computes summaries, and persists `cache_path`.
pub fn load_or_compute_summary_cache(
    entries: &[PathBuf],
    cache_path: &Path,
) -> Result<ClasspathSummary> {
    load_or_compute_summary_cache_with(entries, cache_path, scan_classpath)
}

fn load_or_compute_summary_cache_with<F>(
    entries: &[PathBuf],
    cache_path: &Path,
    mut scan_fn: F,
) -> Result<ClasspathSummary>
where
    F: FnMut(&[PathBuf]) -> Result<ClasspathScanResult>,
{
    let scan = scan_fn(entries)?;
    if scan.incomplete || !scan.invalid_classes.is_empty() {
        let first_detail = scan
            .invalid_classes
            .first()
            .map(|bad| format!("{}: {}", bad.origin, bad.reason))
            .or_else(|| scan.scan_notes.first().cloned())
            .unwrap_or_else(|| "classpath scan was incomplete".to_string());
        bail!("incomplete classpath scan cannot produce complete CHA summary ({first_detail})");
    }
    let fingerprint = scan.classpath_sha256;
    if cache_path.is_file() {
        if let Ok(cached) = read_summary_file(cache_path) {
            if cached.version == SUMMARY_VERSION && cached.classpath_fingerprint == fingerprint {
                return Ok(cached);
            }
        }
    }

    let mut class_views = Vec::with_capacity(scan.classes.len());
    for lc in &scan.classes {
        let cv = parse_class(&lc.bytes)
            .with_context(|| format!("failed to parse class {}", lc.internal_name))?;
        if let Some(expected) = lc.expected_internal_name.as_deref() {
            if cv.this_class.as_ref() != expected {
                bail!(
                    "class file {} this_class '{}' does not match classpath resource name '{expected}'",
                    lc.source_origin,
                    cv.this_class
                );
            }
        }
        class_views.push(cv);
    }

    let summary = compute_classpath_summary(&class_views, fingerprint)?;
    write_summary_file(&summary, cache_path)?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const ACC_PUBLIC: u16 = 0x0001;

    struct MiniCp {
        entries: Vec<Vec<u8>>,
        utf8_map: BTreeMap<String, u16>,
        class_map: BTreeMap<String, u16>,
        nat_map: BTreeMap<(String, String), u16>,
        member_map: BTreeMap<(u8, String, String, String), u16>,
    }

    impl MiniCp {
        fn new() -> Self {
            Self {
                entries: Vec::new(),
                utf8_map: BTreeMap::new(),
                class_map: BTreeMap::new(),
                nat_map: BTreeMap::new(),
                member_map: BTreeMap::new(),
            }
        }

        fn push_entry(&mut self, bytes: Vec<u8>) -> u16 {
            self.entries.push(bytes);
            self.entries.len() as u16
        }

        fn utf8(&mut self, s: &str) -> u16 {
            if let Some(&idx) = self.utf8_map.get(s) {
                return idx;
            }
            let mut b = Vec::with_capacity(3 + s.len());
            b.push(1);
            b.extend_from_slice(&(s.len() as u16).to_be_bytes());
            b.extend_from_slice(s.as_bytes());
            let idx = self.push_entry(b);
            self.utf8_map.insert(s.to_owned(), idx);
            idx
        }

        fn class(&mut self, internal_name: &str) -> u16 {
            if let Some(&idx) = self.class_map.get(internal_name) {
                return idx;
            }
            let name_idx = self.utf8(internal_name);
            let mut b = Vec::with_capacity(3);
            b.push(7);
            b.extend_from_slice(&name_idx.to_be_bytes());
            let idx = self.push_entry(b);
            self.class_map.insert(internal_name.to_owned(), idx);
            idx
        }

        fn nat(&mut self, name: &str, desc: &str) -> u16 {
            let key = (name.to_owned(), desc.to_owned());
            if let Some(&idx) = self.nat_map.get(&key) {
                return idx;
            }
            let n_idx = self.utf8(name);
            let d_idx = self.utf8(desc);
            let mut b = Vec::with_capacity(5);
            b.push(12);
            b.extend_from_slice(&n_idx.to_be_bytes());
            b.extend_from_slice(&d_idx.to_be_bytes());
            let idx = self.push_entry(b);
            self.nat_map.insert(key, idx);
            idx
        }

        fn fieldref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            self.member(9, owner, name, desc)
        }

        fn methodref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            self.member(10, owner, name, desc)
        }

        fn interface_methodref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            self.member(11, owner, name, desc)
        }

        fn method_handle(&mut self, ref_kind: u8, ref_index: u16) -> u16 {
            let mut b = Vec::with_capacity(4);
            b.push(15);
            b.push(ref_kind);
            b.extend_from_slice(&ref_index.to_be_bytes());
            self.push_entry(b)
        }

        fn method_type(&mut self, desc: &str) -> u16 {
            let d_idx = self.utf8(desc);
            let mut b = Vec::with_capacity(3);
            b.push(16);
            b.extend_from_slice(&d_idx.to_be_bytes());
            self.push_entry(b)
        }

        fn invoke_dynamic(&mut self, bsm_idx: u16, name: &str, desc: &str) -> u16 {
            let nat_idx = self.nat(name, desc);
            let mut b = Vec::with_capacity(5);
            b.push(18);
            b.extend_from_slice(&bsm_idx.to_be_bytes());
            b.extend_from_slice(&nat_idx.to_be_bytes());
            self.push_entry(b)
        }

        fn member(&mut self, tag: u8, owner: &str, name: &str, desc: &str) -> u16 {
            let key = (tag, owner.to_owned(), name.to_owned(), desc.to_owned());
            if let Some(&idx) = self.member_map.get(&key) {
                return idx;
            }
            let c_idx = self.class(owner);
            let nat_idx = self.nat(name, desc);
            let mut b = Vec::with_capacity(5);
            b.push(tag);
            b.extend_from_slice(&c_idx.to_be_bytes());
            b.extend_from_slice(&nat_idx.to_be_bytes());
            let idx = self.push_entry(b);
            self.member_map.insert(key, idx);
            idx
        }
    }

    struct MiniField {
        access_flags: u16,
        name: &'static str,
        descriptor: &'static str,
    }

    struct MiniMethod {
        access_flags: u16,
        name: &'static str,
        descriptor: &'static str,
        code: Option<Vec<u8>>,
    }

    fn build_test_class(
        access_flags: u16,
        this_class: &str,
        super_class: Option<&str>,
        interfaces: &[&str],
        fields: &[MiniField],
        methods: &[MiniMethod],
        cp: MiniCp,
    ) -> Vec<u8> {
        build_test_class_with_bsm(
            access_flags,
            this_class,
            super_class,
            interfaces,
            fields,
            methods,
            &[],
            cp,
        )
    }

    fn build_test_class_with_bsm(
        access_flags: u16,
        this_class: &str,
        super_class: Option<&str>,
        interfaces: &[&str],
        fields: &[MiniField],
        methods: &[MiniMethod],
        bsms: &[(u16, Vec<u16>)],
        mut cp: MiniCp,
    ) -> Vec<u8> {
        let this_idx = cp.class(this_class);
        let super_idx = super_class.map_or(0, |s| cp.class(s));
        let iface_idxs: Vec<u16> = interfaces.iter().map(|i| cp.class(i)).collect();

        let field_idxs: Vec<(u16, u16, u16)> = fields
            .iter()
            .map(|f| (f.access_flags, cp.utf8(f.name), cp.utf8(f.descriptor)))
            .collect();

        let code_attr_name = if methods.iter().any(|m| m.code.is_some()) {
            cp.utf8("Code")
        } else {
            0
        };
        let bsm_attr_name = if !bsms.is_empty() {
            cp.utf8("BootstrapMethods")
        } else {
            0
        };
        let method_idxs: Vec<(u16, u16, u16, Option<&[u8]>)> = methods
            .iter()
            .map(|m| {
                (
                    m.access_flags,
                    cp.utf8(m.name),
                    cp.utf8(m.descriptor),
                    m.code.as_deref(),
                )
            })
            .collect();

        let mut out = Vec::new();
        out.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&52u16.to_be_bytes());
        out.extend_from_slice(&((cp.entries.len() + 1) as u16).to_be_bytes());
        for entry in &cp.entries {
            out.extend_from_slice(entry);
        }

        out.extend_from_slice(&access_flags.to_be_bytes());
        out.extend_from_slice(&this_idx.to_be_bytes());
        out.extend_from_slice(&super_idx.to_be_bytes());

        out.extend_from_slice(&(iface_idxs.len() as u16).to_be_bytes());
        for idx in iface_idxs {
            out.extend_from_slice(&idx.to_be_bytes());
        }

        out.extend_from_slice(&(field_idxs.len() as u16).to_be_bytes());
        for (flags, n_idx, d_idx) in field_idxs {
            out.extend_from_slice(&flags.to_be_bytes());
            out.extend_from_slice(&n_idx.to_be_bytes());
            out.extend_from_slice(&d_idx.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes()); // attributes_count
        }

        out.extend_from_slice(&(method_idxs.len() as u16).to_be_bytes());
        for (flags, n_idx, d_idx, code_opt) in method_idxs {
            out.extend_from_slice(&flags.to_be_bytes());
            out.extend_from_slice(&n_idx.to_be_bytes());
            out.extend_from_slice(&d_idx.to_be_bytes());
            if let Some(code) = code_opt {
                out.extend_from_slice(&1u16.to_be_bytes());
                out.extend_from_slice(&code_attr_name.to_be_bytes());
                let attr_len = (2 + 2 + 4 + code.len() + 2 + 2) as u32;
                out.extend_from_slice(&attr_len.to_be_bytes());
                out.extend_from_slice(&16u16.to_be_bytes()); // max_stack
                out.extend_from_slice(&16u16.to_be_bytes()); // max_locals
                out.extend_from_slice(&(code.len() as u32).to_be_bytes());
                out.extend_from_slice(code);
                out.extend_from_slice(&0u16.to_be_bytes()); // exception_table_length
                out.extend_from_slice(&0u16.to_be_bytes()); // attributes_count
            } else {
                out.extend_from_slice(&0u16.to_be_bytes());
            }
        }

        if bsms.is_empty() {
            out.extend_from_slice(&0u16.to_be_bytes());
        } else {
            out.extend_from_slice(&1u16.to_be_bytes());
            out.extend_from_slice(&bsm_attr_name.to_be_bytes());
            let payload_len: usize = 2 + bsms.iter().map(|(_, args)| 4 + args.len() * 2).sum::<usize>();
            out.extend_from_slice(&(payload_len as u32).to_be_bytes());
            out.extend_from_slice(&(bsms.len() as u16).to_be_bytes());
            for (m_ref, args) in bsms {
                out.extend_from_slice(&m_ref.to_be_bytes());
                out.extend_from_slice(&(args.len() as u16).to_be_bytes());
                for a in args {
                    out.extend_from_slice(&a.to_be_bytes());
                }
            }
        }
        out
    }

    fn emit_u16_op(code: &mut Vec<u8>, op: u8, cp_idx: u16) {
        code.push(op);
        code.extend_from_slice(&cp_idx.to_be_bytes());
    }

    fn emit_branch_i16(code: &mut Vec<u8>, op: u8, offset: i16) {
        code.push(op);
        code.extend_from_slice(&offset.to_be_bytes());
    }

    fn find_method<'a>(summary: &'a ClasspathSummary, cls: &str, name: &str) -> &'a MethodSummaryEntry {
        summary
            .methods
            .iter()
            .find(|m| m.class_name == cls && m.method_name == name)
            .expect("method summary must exist")
    }

    #[test]
    fn test_cha_hierarchy_and_virtual_dispatch() {
        let iface_bytes = build_test_class(
            ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT,
            "pkg/Iface",
            Some("java/lang/Object"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC | ACC_ABSTRACT,
                name: "ifaceWork",
                descriptor: "()V",
                code: None,
            }],
            MiniCp::new(),
        );
        let base_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/Base",
            Some("java/lang/Object"),
            &[],
            &[],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "foo",
                    descriptor: "()V",
                    code: Some(vec![OP_RETURN]),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "bar",
                    descriptor: "()V",
                    code: Some(vec![OP_RETURN]),
                },
            ],
            MiniCp::new(),
        );
        let sub_a_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/SubA",
            Some("pkg/Base"),
            &["pkg/Iface"],
            &[],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "foo",
                    descriptor: "()V",
                    code: Some(vec![OP_RETURN]),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "ifaceWork",
                    descriptor: "()V",
                    code: Some(vec![OP_RETURN]),
                },
            ],
            MiniCp::new(),
        );
        let sub_b_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/SubB",
            Some("pkg/Base"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "bar",
                descriptor: "()V",
                code: Some(vec![OP_RETURN]),
            }],
            MiniCp::new(),
        );
        let leaf_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/Leaf",
            Some("pkg/SubA"),
            &[],
            &[],
            &[],
            MiniCp::new(),
        );

        let views = vec![
            parse_class(&iface_bytes).unwrap(),
            parse_class(&base_bytes).unwrap(),
            parse_class(&sub_a_bytes).unwrap(),
            parse_class(&sub_b_bytes).unwrap(),
            parse_class(&leaf_bytes).unwrap(),
        ];

        let h = build_hierarchy(&views);
        assert!(h.is_subclass_of("pkg/Leaf", "pkg/Base"));
        assert!(h.is_subclass_of("pkg/Leaf", "pkg/Iface"));
        assert!(h.is_subclass_of("pkg/Leaf", "java/lang/Object"));
        assert!(!h.is_subclass_of("pkg/Base", "pkg/Leaf"));

        let subs: BTreeSet<String> = h.all_subtypes("pkg/Base");
        assert_eq!(
            subs,
            ["pkg/Leaf", "pkg/SubA", "pkg/SubB"]
                .into_iter()
                .map(str::to_owned)
                .collect()
        );

        assert!(h.final_classes.contains("pkg/Leaf"));
        assert!(h.effectively_final_classes.contains("pkg/Leaf"));
        // Non-ACC_FINAL classes are not effectively final under open-world CHA (CS-06).
        assert!(!h.effectively_final_classes.contains("pkg/SubB"));
        assert!(!h.effectively_final_classes.contains("pkg/Base"));
        assert!(!h.effectively_final_classes.contains("pkg/SubA"));
        assert!(!h.effectively_final_classes.contains("pkg/Iface"));

        let mut defined = BTreeSet::new();
        for (cls, m) in [
            ("pkg/Base", "foo"),
            ("pkg/Base", "bar"),
            ("pkg/SubA", "foo"),
            ("pkg/SubA", "ifaceWork"),
            ("pkg/SubB", "bar"),
        ] {
            defined.insert(MethodId {
                class_name: cls.to_owned(),
                method_name: m.to_owned(),
                descriptor: "()V".to_owned(),
            });
        }

        let foo_targets = h.resolve_virtual_targets("pkg/Base", "foo", "()V", &defined);
        assert_eq!(
            foo_targets,
            vec![
                MethodId {
                    class_name: "pkg/Base".into(),
                    method_name: "foo".into(),
                    descriptor: "()V".into(),
                },
                MethodId {
                    class_name: "pkg/SubA".into(),
                    method_name: "foo".into(),
                    descriptor: "()V".into(),
                },
            ]
        );

        let iface_targets =
            h.resolve_virtual_targets("pkg/Iface", "ifaceWork", "()V", &defined);
        assert_eq!(
            iface_targets,
            vec![MethodId {
                class_name: "pkg/SubA".into(),
                method_name: "ifaceWork".into(),
                descriptor: "()V".into(),
            }]
        );
    }

    #[test]
    fn test_tarjan_scc_mutual_recursion_loops_and_freshness() {
        let mut cp = MiniCp::new();
        let nano_ref = cp.methodref("java/lang/System", "nanoTime", "()J");
        let lock_ref = cp.interface_methodref("java/util/concurrent/locks/Lock", "lock", "()V");
        let shared_field = cp.fieldref("pkg/Svc", "shared", "I");
        let leaked_field = cp.fieldref("pkg/Svc", "leaked", "Ljava/lang/Object;");
        let a_ref = cp.methodref("pkg/Svc", "a", "(Ljava/lang/Object;)V");
        let b_ref = cp.methodref("pkg/Svc", "b", "(Ljava/lang/Object;)V");
        let callee_env_ref = cp.methodref("pkg/Svc", "calleeEnvSync", "()V");
        let base_work_ref = cp.methodref("pkg/WorkerBase", "work", "()V");
        let obj_init = cp.methodref("java/lang/Object", "<init>", "()V");
        let box_cls = cp.class("pkg/Svc");
        let sleep_ref = cp.methodref("java/lang/Thread", "sleep", "(J)V");
        let alloc_ref = cp.methodref("pkg/Svc", "allocFresh", "()Ljava/lang/Object;");

        // a(Object x) -> b(x)
        let mut code_a = vec![OP_ALOAD_0];
        emit_u16_op(&mut code_a, OP_INVOKESTATIC, b_ref);
        code_a.push(OP_RETURN);

        // b(Object y) -> a(y); shared = 1; leaked = y
        let mut code_b = vec![OP_ALOAD_0];
        emit_u16_op(&mut code_b, OP_INVOKESTATIC, a_ref);
        code_b.push(OP_ICONST_M1);
        emit_u16_op(&mut code_b, OP_PUTSTATIC, shared_field);
        code_b.push(OP_ALOAD_0);
        emit_u16_op(&mut code_b, OP_PUTSTATIC, leaked_field);
        code_b.push(OP_RETURN);

        // calleeEnvSync(): calls nanoTime() and lock()
        let mut code_env_sync = Vec::new();
        emit_u16_op(&mut code_env_sync, OP_INVOKESTATIC, nano_ref);
        code_env_sync.push(OP_POP2);
        code_env_sync.push(OP_ACONST_NULL);
        emit_u16_op(&mut code_env_sync, OP_INVOKEINTERFACE, lock_ref);
        code_env_sync.push(1);
        code_env_sync.push(0);
        code_env_sync.push(OP_RETURN);

        // callerEnvSync(): calls calleeEnvSync()
        let mut code_caller_env = Vec::new();
        emit_u16_op(&mut code_caller_env, OP_INVOKESTATIC, callee_env_ref);
        code_caller_env.push(OP_RETURN);

        // dispatch(WorkerBase w): invokes w.work()
        let mut code_dispatch = vec![OP_ALOAD_0];
        emit_u16_op(&mut code_dispatch, OP_INVOKEVIRTUAL, base_work_ref);
        code_dispatch.push(OP_RETURN);

        // spinLoop(): bci 0 GOTO 0 (backward branch with no sync)
        let mut code_spin = Vec::new();
        emit_branch_i16(&mut code_spin, OP_GOTO, 0);

        // sleepLoop(): bci 0 LCONST_0; INVOKESTATIC sleep; GOTO -4
        let mut code_sleep_loop = vec![OP_LCONST_0];
        emit_u16_op(&mut code_sleep_loop, OP_INVOKESTATIC, sleep_ref);
        emit_branch_i16(&mut code_sleep_loop, OP_GOTO, -4);

        // allocFresh(): NEW Svc; DUP; INVOKESPECIAL Object.<init>; ARETURN
        let mut code_alloc = Vec::new();
        emit_u16_op(&mut code_alloc, OP_NEW, box_cls);
        code_alloc.push(OP_DUP);
        emit_u16_op(&mut code_alloc, OP_INVOKESPECIAL, obj_init);
        code_alloc.push(OP_ARETURN);

        // wrapFresh(): INVOKESTATIC allocFresh; ARETURN
        let mut code_wrap_fresh = Vec::new();
        emit_u16_op(&mut code_wrap_fresh, OP_INVOKESTATIC, alloc_ref);
        code_wrap_fresh.push(OP_ARETURN);

        // notFresh(Object p): ALOAD_0; ARETURN
        let code_not_fresh = vec![OP_ALOAD_0, OP_ARETURN];

        let svc_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/Svc",
            Some("java/lang/Object"),
            &[],
            &[
                MiniField {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "shared",
                    descriptor: "I",
                },
                MiniField {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "leaked",
                    descriptor: "Ljava/lang/Object;",
                },
            ],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "a",
                    descriptor: "(Ljava/lang/Object;)V",
                    code: Some(code_a),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "b",
                    descriptor: "(Ljava/lang/Object;)V",
                    code: Some(code_b),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "calleeEnvSync",
                    descriptor: "()V",
                    code: Some(code_env_sync),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "callerEnvSync",
                    descriptor: "()V",
                    code: Some(code_caller_env),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "dispatch",
                    descriptor: "(Lpkg/WorkerBase;)V",
                    code: Some(code_dispatch),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "spinLoop",
                    descriptor: "()V",
                    code: Some(code_spin),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "sleepLoop",
                    descriptor: "()V",
                    code: Some(code_sleep_loop),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "allocFresh",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(code_alloc),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "wrapFresh",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(code_wrap_fresh),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "notFresh",
                    descriptor: "(Ljava/lang/Object;)Ljava/lang/Object;",
                    code: Some(code_not_fresh),
                },
            ],
            cp,
        );

        let base_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/WorkerBase",
            Some("java/lang/Object"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "work",
                descriptor: "()V",
                code: Some(vec![OP_RETURN]),
            }],
            MiniCp::new(),
        );

        let mut sub_cp = MiniCp::new();
        let sub_shared_field = sub_cp.fieldref("pkg/Svc", "shared", "I");
        let mut sub_work = vec![OP_ICONST_M1];
        emit_u16_op(&mut sub_work, OP_PUTSTATIC, sub_shared_field);
        sub_work.push(OP_RETURN);

        let sub_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/WorkerSub",
            Some("pkg/WorkerBase"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "work",
                descriptor: "()V",
                code: Some(sub_work),
            }],
            sub_cp,
        );

        let views = vec![
            parse_class(&svc_bytes).unwrap(),
            parse_class(&base_bytes).unwrap(),
            parse_class(&sub_bytes).unwrap(),
        ];

        let summary = compute_classpath_summary(&views, [7u8; 32]).unwrap();

        let m_a = find_method(&summary, "pkg/Svc", "a");
        let m_b = find_method(&summary, "pkg/Svc", "b");
        assert_ne!(m_b.flags & FLAG_WRITES_SHARED, 0);
        assert_ne!(m_b.flags & 0x0040, 0, "b's arg 0 escapes");
        assert_ne!(
            m_a.flags & FLAG_WRITES_SHARED,
            0,
            "a must inherit WRITES_SHARED from mutual recursion with b"
        );
        assert_ne!(
            m_a.flags & 0x0040,
            0,
            "a must inherit arg 0 escape through mutual recursion with b"
        );
        assert_ne!(m_a.flags & FLAG_IS_EFFECTIVELY_FINAL_CLASS, 0);
        assert_eq!(m_a.flags & FLAG_RESERVED, 0);

        let m_caller_env = find_method(&summary, "pkg/Svc", "callerEnvSync");
        assert_ne!(m_caller_env.flags & FLAG_HAS_ENV_OR_CLOCK, 0);
        assert_ne!(m_caller_env.flags & FLAG_HAS_SYNC, 0);

        let m_dispatch = find_method(&summary, "pkg/Svc", "dispatch");
        assert_ne!(
            m_dispatch.flags & FLAG_WRITES_SHARED,
            0,
            "polymorphic CHA dispatch must see WorkerSub.work writing shared field"
        );

        let m_spin = find_method(&summary, "pkg/Svc", "spinLoop");
        assert_ne!(m_spin.flags & FLAG_HAS_YIELD_FREE_LOOP, 0);

        let m_sleep = find_method(&summary, "pkg/Svc", "sleepLoop");
        assert_eq!(m_sleep.flags & FLAG_HAS_YIELD_FREE_LOOP, 0);
        assert_ne!(m_sleep.flags & FLAG_HAS_SYNC, 0);

        let m_alloc = find_method(&summary, "pkg/Svc", "allocFresh");
        assert_ne!(m_alloc.flags & FLAG_RETURNS_FRESH, 0);

        let m_wrap = find_method(&summary, "pkg/Svc", "wrapFresh");
        assert_ne!(m_wrap.flags & FLAG_RETURNS_FRESH, 0);

        let m_not_fresh = find_method(&summary, "pkg/Svc", "notFresh");
        assert_eq!(m_not_fresh.flags & FLAG_RETURNS_FRESH, 0);
    }

    #[test]
    fn test_effectively_final_fields_static_and_instance() {
        let mut cp_good = MiniCp::new();
        let const_s = cp_good.fieldref("pkg/Good", "CONST_S", "I");
        let mut_s = cp_good.fieldref("pkg/Good", "MUT_S", "I");
        let vol_s = cp_good.fieldref("pkg/Good", "VOL_S", "I");
        let good_f = cp_good.fieldref("pkg/Good", "goodInst", "I");
        let mut_f = cp_good.fieldref("pkg/Good", "mutInst", "I");
        let obj_init = cp_good.methodref("java/lang/Object", "<init>", "()V");

        // <clinit>: writes CONST_S, MUT_S, VOL_S
        let mut clinit_code = vec![OP_ICONST_M1];
        emit_u16_op(&mut clinit_code, OP_PUTSTATIC, const_s);
        clinit_code.push(OP_ICONST_M1);
        emit_u16_op(&mut clinit_code, OP_PUTSTATIC, mut_s);
        clinit_code.push(OP_ICONST_M1);
        emit_u16_op(&mut clinit_code, OP_PUTSTATIC, vol_s);
        clinit_code.push(OP_RETURN);

        // <init>: calls super.<init>(), writes this.goodInst = 1, this.mutInst = 1 (no `this` escape)
        let mut init_code = vec![OP_ALOAD_0];
        emit_u16_op(&mut init_code, OP_INVOKESPECIAL, obj_init);
        init_code.push(OP_ALOAD_0);
        init_code.push(OP_ICONST_M1);
        emit_u16_op(&mut init_code, OP_PUTFIELD, good_f);
        init_code.push(OP_ALOAD_0);
        init_code.push(OP_ICONST_M1);
        emit_u16_op(&mut init_code, OP_PUTFIELD, mut_f);
        init_code.push(OP_RETURN);

        // readConst(): reads CONST_S (should NOT set READS_SHARED)
        let mut read_const_code = Vec::new();
        emit_u16_op(&mut read_const_code, OP_GETSTATIC, const_s);
        read_const_code.push(OP_IRETURN);

        // readGoodInst(): reads this.goodInst (should NOT set READS_SHARED)
        let mut read_good_inst = vec![OP_ALOAD_0];
        emit_u16_op(&mut read_good_inst, OP_GETFIELD, good_f);
        read_good_inst.push(OP_IRETURN);

        // mutate(): writes MUT_S and this.mutInst
        let mut mutate_code = vec![OP_ICONST_M1];
        emit_u16_op(&mut mutate_code, OP_PUTSTATIC, mut_s);
        mutate_code.push(OP_ALOAD_0);
        mutate_code.push(OP_ICONST_M1);
        emit_u16_op(&mut mutate_code, OP_PUTFIELD, mut_f);
        mutate_code.push(OP_RETURN);

        let good_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/Good",
            Some("java/lang/Object"),
            &[],
            &[
                MiniField {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "CONST_S",
                    descriptor: "I",
                },
                MiniField {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "MUT_S",
                    descriptor: "I",
                },
                MiniField {
                    access_flags: ACC_PUBLIC | ACC_STATIC | ACC_VOLATILE,
                    name: "VOL_S",
                    descriptor: "I",
                },
                MiniField {
                    access_flags: ACC_PUBLIC,
                    name: "goodInst",
                    descriptor: "I",
                },
                MiniField {
                    access_flags: ACC_PUBLIC,
                    name: "mutInst",
                    descriptor: "I",
                },
            ],
            &[
                MiniMethod {
                    access_flags: ACC_STATIC,
                    name: "<clinit>",
                    descriptor: "()V",
                    code: Some(clinit_code),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "<init>",
                    descriptor: "()V",
                    code: Some(init_code),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "readConst",
                    descriptor: "()I",
                    code: Some(read_const_code),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "readGoodInst",
                    descriptor: "()I",
                    code: Some(read_good_inst),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "mutate",
                    descriptor: "()V",
                    code: Some(mutate_code),
                },
            ],
            cp_good,
        );

        // BadEscape: <init> writes `this.x = 1` AND leaks `this` into static `LEAKED`
        let mut cp_bad = MiniCp::new();
        let bad_x = cp_bad.fieldref("pkg/BadEscape", "x", "I");
        let bad_leaked = cp_bad.fieldref("pkg/BadEscape", "LEAKED", "Lpkg/BadEscape;");
        let bad_obj_init = cp_bad.methodref("java/lang/Object", "<init>", "()V");
        let mut bad_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut bad_init, OP_INVOKESPECIAL, bad_obj_init);
        bad_init.push(OP_ALOAD_0);
        bad_init.push(OP_ICONST_M1);
        emit_u16_op(&mut bad_init, OP_PUTFIELD, bad_x);
        bad_init.push(OP_ALOAD_0);
        emit_u16_op(&mut bad_init, OP_PUTSTATIC, bad_leaked);
        bad_init.push(OP_RETURN);

        let bad_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/BadEscape",
            Some("java/lang/Object"),
            &[],
            &[
                MiniField {
                    access_flags: ACC_PUBLIC,
                    name: "x",
                    descriptor: "I",
                },
                MiniField {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "LEAKED",
                    descriptor: "Lpkg/BadEscape;",
                },
            ],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "<init>",
                descriptor: "()V",
                code: Some(bad_init),
            }],
            cp_bad,
        );

        let views = vec![
            parse_class(&good_bytes).unwrap(),
            parse_class(&bad_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [1u8; 32]).unwrap();

        let ef_set: BTreeMap<(String, String), u8> = summary
            .effectively_final_fields
            .iter()
            .map(|f| ((f.owner.clone(), f.name.clone()), f.ef_flags))
            .collect();

        assert_eq!(
            ef_set.get(&("pkg/Good".into(), "CONST_S".into())),
            Some(&EF_STATIC_CLINIT_ONLY)
        );
        assert_eq!(
            ef_set.get(&("pkg/Good".into(), "goodInst".into())),
            Some(&EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED)
        );
        assert!(!ef_set.contains_key(&("pkg/Good".into(), "MUT_S".into())));
        assert!(!ef_set.contains_key(&("pkg/Good".into(), "VOL_S".into())));
        assert!(!ef_set.contains_key(&("pkg/Good".into(), "mutInst".into())));
        assert!(!ef_set.contains_key(&("pkg/BadEscape".into(), "x".into())));

        let m_read_const = find_method(&summary, "pkg/Good", "readConst");
        assert_eq!(m_read_const.flags & FLAG_READS_SHARED, 0);

        let m_read_good_inst = find_method(&summary, "pkg/Good", "readGoodInst");
        assert_eq!(m_read_good_inst.flags & FLAG_READS_SHARED, 0);

        let m_mutate = find_method(&summary, "pkg/Good", "mutate");
        assert_ne!(m_mutate.flags & FLAG_WRITES_SHARED, 0);
    }

    #[test]
    fn test_binary_codec_exact_layout_roundtrip_and_errors() {
        let fp = [0xABu8; 32];
        let summary = ClasspathSummary {
            version: SUMMARY_VERSION,
            classpath_fingerprint: fp,
            methods: vec![
                MethodSummaryEntry {
                    class_name: "b/B".into(),
                    method_name: "m".into(),
                    descriptor: "()V".into(),
                    flags: FLAG_READS_SHARED | FLAG_RESERVED,
                },
                MethodSummaryEntry {
                    class_name: "a/A".into(),
                    method_name: "f".into(),
                    descriptor: "(I)Z".into(),
                    flags: FLAG_HAS_SYNC | FLAG_IS_EFFECTIVELY_FINAL_CLASS,
                },
            ],
            effectively_final_fields: vec![EffectivelyFinalField {
                owner: "a/A".into(),
                name: "K".into(),
                descriptor: "I".into(),
                ef_flags: EF_STATIC_CLINIT_ONLY,
            }],
        };

        let bin = write_summary_bin(&summary).unwrap();
        assert_eq!(&bin[0..8], b"RWCSUM01");
        assert_eq!(&bin[8..12], &SUMMARY_VERSION.to_be_bytes());
        assert_eq!(&bin[12..44], &fp);
        assert_eq!(&bin[44..48], &2u32.to_be_bytes());

        // First entry on wire must be sorted ("a/A", "f", "(I)Z").
        assert_eq!(&bin[48..50], &3u16.to_be_bytes());
        assert_eq!(&bin[50..53], b"a/A");

        let decoded = read_summary_bin(&bin).unwrap();
        assert_eq!(decoded.version, SUMMARY_VERSION);
        assert_eq!(decoded.classpath_fingerprint, fp);
        assert_eq!(decoded.methods.len(), 2);
        assert_eq!(decoded.methods[0].class_name, "a/A");
        assert_eq!(decoded.methods[1].class_name, "b/B");
        assert_eq!(decoded.methods[1].flags, FLAG_READS_SHARED);
        assert_eq!(decoded.effectively_final_fields, summary.effectively_final_fields);

        // Invalid magic
        let mut bad_magic = bin.clone();
        bad_magic[0] = b'X';
        assert!(read_summary_bin(&bad_magic).is_err());

        // Old/invalid version (v1 cache must be rejected after v2 bump)
        let mut bad_ver = bin.clone();
        bad_ver[11] = 1;
        assert!(read_summary_bin(&bad_ver).is_err());

        // Truncated buffer
        assert!(read_summary_bin(&bin[..bin.len() - 1]).is_err());

        // Trailing bytes
        let mut trailing = bin.clone();
        trailing.push(0x00);
        assert!(read_summary_bin(&trailing).is_err());
    }

    #[test]
    fn test_file_roundtrip_and_summary_cache() {
        let dir = tempdir().unwrap();
        let classes_dir = dir.path().join("classes");
        let pkg_dir = classes_dir.join("pkg");
        fs::create_dir_all(&pkg_dir).unwrap();

        let cls1 = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/Cached",
            Some("java/lang/Object"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC | ACC_STATIC,
                name: "ping",
                descriptor: "()V",
                code: Some(vec![OP_RETURN]),
            }],
            MiniCp::new(),
        );
        let class_path = pkg_dir.join("Cached.class");
        fs::write(&class_path, &cls1).unwrap();

        let cache_path = dir.path().join(".rewind").join("class-summary-v1.bin");
        let s1 = load_or_compute_summary_cache(&[classes_dir.clone()], &cache_path).unwrap();
        assert!(cache_path.is_file());
        assert_eq!(s1.methods.len(), 1);
        assert_ne!(
            s1.methods[0].flags & FLAG_IS_EFFECTIVELY_FINAL_CLASS,
            0
        );

        let direct_read = read_summary_file(&cache_path).unwrap();
        assert_eq!(direct_read, s1);

        // Second load with unchanged classpath returns identical cached summary.
        let s2 = load_or_compute_summary_cache(&[classes_dir.clone()], &cache_path).unwrap();
        assert_eq!(s2, s1);

        // Mutating a class changes fingerprint and forces recomputation.
        let cls2 = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/Cached",
            Some("java/lang/Object"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC | ACC_STATIC | ACC_SYNCHRONIZED,
                name: "ping",
                descriptor: "()V",
                code: Some(vec![OP_RETURN]),
            }],
            MiniCp::new(),
        );
        fs::write(&class_path, &cls2).unwrap();

        let s3 = load_or_compute_summary_cache(&[classes_dir], &cache_path).unwrap();
        assert_ne!(s3.classpath_fingerprint, s1.classpath_fingerprint);
        assert_ne!(s3.methods[0].flags & FLAG_HAS_SYNC, 0);
    }

    #[test]
    fn cs01_abstract_and_overridden_methods_fold_virtual_effects_and_clear_returns_fresh() {
        let iface_bytes = build_test_class(
            ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT,
            "pkg/Iface",
            Some("java/lang/Object"),
            &[],
            &[],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_ABSTRACT,
                    name: "work",
                    descriptor: "()V",
                    code: None,
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_ABSTRACT,
                    name: "open",
                    descriptor: "()Ljava/lang/Object;",
                    code: None,
                },
            ],
            MiniCp::new(),
        );

        let mut cp_base = MiniCp::new();
        let base_cls = cp_base.class("pkg/Base");
        let obj_init = cp_base.methodref("java/lang/Object", "<init>", "()V");
        let mut base_make = Vec::new();
        emit_u16_op(&mut base_make, OP_NEW, base_cls);
        base_make.push(OP_DUP);
        emit_u16_op(&mut base_make, OP_INVOKESPECIAL, obj_init);
        base_make.push(OP_ARETURN);

        let base_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/Base",
            Some("java/lang/Object"),
            &[],
            &[],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "act",
                    descriptor: "()V",
                    code: Some(vec![OP_RETURN]),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "make",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(base_make),
                },
            ],
            cp_base,
        );

        let mut cp_sub = MiniCp::new();
        let shared_f = cp_sub.fieldref("pkg/Sub", "shared", "I");
        let cached_f = cp_sub.fieldref("pkg/Sub", "cached", "Ljava/lang/Object;");
        let mut sub_write = vec![OP_ICONST_M1];
        emit_u16_op(&mut sub_write, OP_PUTSTATIC, shared_f);
        sub_write.push(OP_RETURN);
        let mut sub_make = Vec::new();
        emit_u16_op(&mut sub_make, OP_GETSTATIC, cached_f);
        sub_make.push(OP_ARETURN);

        let sub_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/Sub",
            Some("pkg/Base"),
            &["pkg/Iface"],
            &[
                MiniField {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "shared",
                    descriptor: "I",
                },
                MiniField {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "cached",
                    descriptor: "Ljava/lang/Object;",
                },
            ],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "work",
                    descriptor: "()V",
                    code: Some(sub_write.clone()),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "act",
                    descriptor: "()V",
                    code: Some(sub_write),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "make",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(sub_make),
                },
            ],
            cp_sub,
        );

        let mut cp_fin = MiniCp::new();
        let fin_cls = cp_fin.class("pkg/FinalMaker");
        let fin_obj_init = cp_fin.methodref("java/lang/Object", "<init>", "()V");
        let mut fin_make = Vec::new();
        emit_u16_op(&mut fin_make, OP_NEW, fin_cls);
        fin_make.push(OP_DUP);
        emit_u16_op(&mut fin_make, OP_INVOKESPECIAL, fin_obj_init);
        fin_make.push(OP_ARETURN);
        let fin_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/FinalMaker",
            Some("java/lang/Object"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "make",
                descriptor: "()Ljava/lang/Object;",
                code: Some(fin_make),
            }],
            cp_fin,
        );

        let views = vec![
            parse_class(&iface_bytes).unwrap(),
            parse_class(&base_bytes).unwrap(),
            parse_class(&sub_bytes).unwrap(),
            parse_class(&fin_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [1u8; 32]).unwrap();

        let iface_work = find_method(&summary, "pkg/Iface", "work");
        assert_ne!(iface_work.flags & FLAG_READS_SHARED, 0);
        assert_ne!(iface_work.flags & FLAG_WRITES_SHARED, 0);
        assert!(!is_pure_method_flags(iface_work.flags));

        let iface_open = find_method(&summary, "pkg/Iface", "open");
        assert_ne!(iface_open.flags & FLAG_READS_SHARED, 0);
        assert_ne!(iface_open.flags & FLAG_WRITES_SHARED, 0);
        assert_eq!(iface_open.flags & FLAG_RETURNS_FRESH, 0);

        let base_act = find_method(&summary, "pkg/Base", "act");
        assert_ne!(base_act.flags & FLAG_WRITES_SHARED, 0);

        let base_make = find_method(&summary, "pkg/Base", "make");
        assert_eq!(base_make.flags & FLAG_RETURNS_FRESH, 0);

        let fin_make_m = find_method(&summary, "pkg/FinalMaker", "make");
        assert_ne!(fin_make_m.flags & FLAG_RETURNS_FRESH, 0);
        assert!(is_pure_method_flags(fin_make_m.flags));
    }

    #[test]
    fn cs02_interprocedural_init_this_escape_and_super_init_invalidate_effectively_final() {
        let mut cp_helper = MiniCp::new();
        let leaked_f = cp_helper.fieldref("pkg/Helper", "leaked", "Ljava/lang/Object;");
        let mut leak_code = vec![OP_ALOAD_0];
        emit_u16_op(&mut leak_code, OP_PUTSTATIC, leaked_f);
        leak_code.push(OP_RETURN);
        let helper_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/Helper",
            Some("java/lang/Object"),
            &[],
            &[MiniField {
                access_flags: ACC_PUBLIC | ACC_STATIC,
                name: "leaked",
                descriptor: "Ljava/lang/Object;",
            }],
            &[MiniMethod {
                access_flags: ACC_PUBLIC | ACC_STATIC,
                name: "leak",
                descriptor: "(Ljava/lang/Object;)V",
                code: Some(leak_code),
            }],
            cp_helper,
        );

        let mut cp_base = MiniCp::new();
        let obj_init = cp_base.methodref("java/lang/Object", "<init>", "()V");
        let base_b = cp_base.fieldref("pkg/Base", "b", "I");
        let helper_leak = cp_base.methodref("pkg/Helper", "leak", "(Ljava/lang/Object;)V");
        let mut base_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut base_init, OP_INVOKESPECIAL, obj_init);
        base_init.push(OP_ALOAD_0);
        base_init.push(OP_ICONST_M1);
        emit_u16_op(&mut base_init, OP_PUTFIELD, base_b);
        base_init.push(OP_ALOAD_0);
        emit_u16_op(&mut base_init, OP_INVOKESTATIC, helper_leak);
        base_init.push(OP_RETURN);
        let base_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/Base",
            Some("java/lang/Object"),
            &[],
            &[MiniField {
                access_flags: ACC_PUBLIC,
                name: "b",
                descriptor: "I",
            }],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "<init>",
                descriptor: "()V",
                code: Some(base_init),
            }],
            cp_base,
        );

        let mut cp_child = MiniCp::new();
        let base_init_ref = cp_child.methodref("pkg/Base", "<init>", "()V");
        let child_c = cp_child.fieldref("pkg/Child", "c", "I");
        let mut child_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut child_init, OP_INVOKESPECIAL, base_init_ref);
        child_init.push(OP_ALOAD_0);
        child_init.push(OP_ICONST_M1);
        emit_u16_op(&mut child_init, OP_PUTFIELD, child_c);
        child_init.push(OP_RETURN);
        let child_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/Child",
            Some("pkg/Base"),
            &[],
            &[MiniField {
                access_flags: ACC_PUBLIC,
                name: "c",
                descriptor: "I",
            }],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "<init>",
                descriptor: "()V",
                code: Some(child_init),
            }],
            cp_child,
        );

        let mut cp_ext = MiniCp::new();
        let ext_super_init = cp_ext.methodref("java/util/AbstractList", "<init>", "()V");
        let ext_d = cp_ext.fieldref("pkg/ExtChild", "d", "I");
        let mut ext_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut ext_init, OP_INVOKESPECIAL, ext_super_init);
        ext_init.push(OP_ALOAD_0);
        ext_init.push(OP_ICONST_M1);
        emit_u16_op(&mut ext_init, OP_PUTFIELD, ext_d);
        ext_init.push(OP_RETURN);
        let ext_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/ExtChild",
            Some("java/util/AbstractList"),
            &[],
            &[MiniField {
                access_flags: ACC_PUBLIC,
                name: "d",
                descriptor: "I",
            }],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "<init>",
                descriptor: "()V",
                code: Some(ext_init),
            }],
            cp_ext,
        );

        let views = vec![
            parse_class(&helper_bytes).unwrap(),
            parse_class(&base_bytes).unwrap(),
            parse_class(&child_bytes).unwrap(),
            parse_class(&ext_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [2u8; 32]).unwrap();
        let ef_owners: BTreeSet<(String, String)> = summary
            .effectively_final_fields
            .iter()
            .map(|f| (f.owner.clone(), f.name.clone()))
            .collect();

        assert!(!ef_owners.contains(&("pkg/Base".into(), "b".into())));
        assert!(!ef_owners.contains(&("pkg/Child".into(), "c".into())));
        assert!(!ef_owners.contains(&("pkg/ExtChild".into(), "d".into())));
    }

    #[test]
    fn cs03_escaped_fresh_allocation_and_wrapper_do_not_get_returns_fresh() {
        let mut cp = MiniCp::new();
        let esc_cls = cp.class("pkg/Esc");
        let obj_init = cp.methodref("java/lang/Object", "<init>", "()V");
        let leaked_f = cp.fieldref("pkg/Esc", "leaked", "Ljava/lang/Object;");
        let leak_m = cp.methodref("pkg/Esc", "leak", "(Ljava/lang/Object;)V");
        let alloc_m = cp.methodref("pkg/Esc", "allocFresh", "()Ljava/lang/Object;");

        let mut leak_code = vec![OP_ALOAD_0];
        emit_u16_op(&mut leak_code, OP_PUTSTATIC, leaked_f);
        leak_code.push(OP_RETURN);

        let mut alloc_fresh = Vec::new();
        emit_u16_op(&mut alloc_fresh, OP_NEW, esc_cls);
        alloc_fresh.push(OP_DUP);
        emit_u16_op(&mut alloc_fresh, OP_INVOKESPECIAL, obj_init);
        alloc_fresh.push(OP_ARETURN);

        let mut alloc_leak_field = Vec::new();
        emit_u16_op(&mut alloc_leak_field, OP_NEW, esc_cls);
        alloc_leak_field.push(OP_DUP);
        emit_u16_op(&mut alloc_leak_field, OP_INVOKESPECIAL, obj_init);
        alloc_leak_field.push(OP_DUP);
        emit_u16_op(&mut alloc_leak_field, OP_PUTSTATIC, leaked_f);
        alloc_leak_field.push(OP_ARETURN);

        let mut alloc_leak_helper = Vec::new();
        emit_u16_op(&mut alloc_leak_helper, OP_NEW, esc_cls);
        alloc_leak_helper.push(OP_DUP);
        emit_u16_op(&mut alloc_leak_helper, OP_INVOKESPECIAL, obj_init);
        alloc_leak_helper.push(OP_DUP);
        emit_u16_op(&mut alloc_leak_helper, OP_INVOKESTATIC, leak_m);
        alloc_leak_helper.push(OP_ARETURN);

        let mut wrap_leak = Vec::new();
        emit_u16_op(&mut wrap_leak, OP_INVOKESTATIC, alloc_m);
        wrap_leak.push(OP_DUP);
        emit_u16_op(&mut wrap_leak, OP_INVOKESTATIC, leak_m);
        wrap_leak.push(OP_ARETURN);

        let mut wrap_clean = Vec::new();
        emit_u16_op(&mut wrap_clean, OP_INVOKESTATIC, alloc_m);
        wrap_clean.push(OP_ARETURN);

        let bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/Esc",
            Some("java/lang/Object"),
            &[],
            &[MiniField {
                access_flags: ACC_PUBLIC | ACC_STATIC,
                name: "leaked",
                descriptor: "Ljava/lang/Object;",
            }],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "leak",
                    descriptor: "(Ljava/lang/Object;)V",
                    code: Some(leak_code),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "allocFresh",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(alloc_fresh),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "allocThenLeakField",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(alloc_leak_field),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "allocThenLeakHelper",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(alloc_leak_helper),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "wrapThenLeak",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(wrap_leak),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "wrapClean",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(wrap_clean),
                },
            ],
            cp,
        );

        let summary = compute_classpath_summary(&[parse_class(&bytes).unwrap()], [3u8; 32]).unwrap();
        assert_ne!(find_method(&summary, "pkg/Esc", "allocFresh").flags & FLAG_RETURNS_FRESH, 0);
        assert_ne!(find_method(&summary, "pkg/Esc", "wrapClean").flags & FLAG_RETURNS_FRESH, 0);
        assert_eq!(
            find_method(&summary, "pkg/Esc", "allocThenLeakField").flags & FLAG_RETURNS_FRESH,
            0
        );
        assert_eq!(
            find_method(&summary, "pkg/Esc", "allocThenLeakHelper").flags & FLAG_RETURNS_FRESH,
            0
        );
        assert_eq!(
            find_method(&summary, "pkg/Esc", "wrapThenLeak").flags & FLAG_RETURNS_FRESH,
            0
        );
    }

    #[test]
    fn cs03_copy_ctor_and_zero_putfield_and_varhandle_not_effectively_final() {
        let mut cp_dto = MiniCp::new();
        let obj_init = cp_dto.methodref("java/lang/Object", "<init>", "()V");
        let copied_f = cp_dto.fieldref("pkg/CopyAndDto", "copied", "I");
        let final_f = cp_dto.fieldref("pkg/CopyAndDto", "goodFinal", "I");
        let mut copy_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut copy_init, OP_INVOKESPECIAL, obj_init);
        copy_init.push(OP_ALOAD_0);
        copy_init.push(OP_ICONST_M1);
        emit_u16_op(&mut copy_init, OP_PUTFIELD, final_f);
        copy_init.push(OP_ALOAD_1);
        copy_init.push(OP_ICONST_M1);
        emit_u16_op(&mut copy_init, OP_PUTFIELD, copied_f);
        copy_init.push(OP_RETURN);

        let dto_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/CopyAndDto",
            Some("java/lang/Object"),
            &[],
            &[
                MiniField {
                    access_flags: ACC_PUBLIC,
                    name: "copied",
                    descriptor: "I",
                },
                MiniField {
                    access_flags: ACC_PUBLIC,
                    name: "injected",
                    descriptor: "I",
                },
                MiniField {
                    access_flags: ACC_PUBLIC | ACC_FINAL,
                    name: "goodFinal",
                    descriptor: "I",
                },
            ],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "<init>",
                descriptor: "(Lpkg/CopyAndDto;)V",
                code: Some(copy_init),
            }],
            cp_dto,
        );

        let mut cp_vh = MiniCp::new();
        let vh_obj_init = cp_vh.methodref("java/lang/Object", "<init>", "()V");
        let vh_x = cp_vh.fieldref("pkg/VhTarget", "x", "I");
        let vh_cls = cp_vh.class("pkg/VhTarget");
        let find_vh = cp_vh.methodref(
            "java/lang/invoke/MethodHandles$Lookup",
            "findVarHandle",
            "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
        );
        let mut vh_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut vh_init, OP_INVOKESPECIAL, vh_obj_init);
        vh_init.push(OP_ALOAD_0);
        vh_init.push(OP_ICONST_M1);
        emit_u16_op(&mut vh_init, OP_PUTFIELD, vh_x);
        vh_init.push(OP_RETURN);

        let mut vh_clinit = vec![OP_ACONST_NULL];
        vh_clinit.push(OP_LDC_W);
        vh_clinit.extend_from_slice(&vh_cls.to_be_bytes());
        vh_clinit.push(OP_ACONST_NULL);
        vh_clinit.push(OP_ACONST_NULL);
        emit_u16_op(&mut vh_clinit, OP_INVOKEVIRTUAL, find_vh);
        vh_clinit.push(OP_POP);
        vh_clinit.push(OP_RETURN);

        let vh_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/VhTarget",
            Some("java/lang/Object"),
            &[],
            &[MiniField {
                access_flags: ACC_PUBLIC,
                name: "x",
                descriptor: "I",
            }],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "<init>",
                    descriptor: "()V",
                    code: Some(vh_init),
                },
                MiniMethod {
                    access_flags: ACC_STATIC,
                    name: "<clinit>",
                    descriptor: "()V",
                    code: Some(vh_clinit),
                },
            ],
            cp_vh,
        );

        let views = vec![
            parse_class(&dto_bytes).unwrap(),
            parse_class(&vh_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [4u8; 32]).unwrap();
        let ef_set: BTreeMap<(String, String), u8> = summary
            .effectively_final_fields
            .iter()
            .map(|f| ((f.owner.clone(), f.name.clone()), f.ef_flags))
            .collect();

        assert!(!ef_set.contains_key(&("pkg/CopyAndDto".into(), "copied".into())));
        assert!(!ef_set.contains_key(&("pkg/CopyAndDto".into(), "injected".into())));
        assert_eq!(
            ef_set.get(&("pkg/CopyAndDto".into(), "goodFinal".into())),
            Some(&EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED)
        );
        assert!(!ef_set.contains_key(&("pkg/VhTarget".into(), "x".into())));
    }

    #[test]
    fn cs05_stratified_yield_free_loop_not_poisoned_by_scc_order() {
        let mut cp = MiniCp::new();
        let a_ref = cp.methodref("pkg/Loops", "a", "()V");
        let b_ref = cp.methodref("pkg/Loops", "b", "()V");
        let lock_ref = cp.interface_methodref("java/util/concurrent/locks/Lock", "lock", "()V");

        // a(): bci 0 INVOKESTATIC b(); bci 3 GOTO 0 (loops through b)
        let mut code_a = Vec::new();
        emit_u16_op(&mut code_a, OP_INVOKESTATIC, b_ref);
        emit_branch_i16(&mut code_a, OP_GOTO, -3);

        // b(): calls Lock.lock() then calls a() (mutual recursion SCC {a, b})
        let mut code_b = vec![OP_ACONST_NULL];
        emit_u16_op(&mut code_b, OP_INVOKEINTERFACE, lock_ref);
        code_b.push(1);
        code_b.push(0);
        code_b.push(OP_ICONST_M1);
        emit_branch_i16(&mut code_b, OP_IFEQ, 6);
        emit_u16_op(&mut code_b, OP_INVOKESTATIC, a_ref);
        code_b.push(OP_RETURN);

        // branchSpin(): loop header bci 0: ICONST_M1; bci 1: IFEQ +12 -> bci 13; bci 4: ACONST_NULL;
        // bci 5: lock(); bci 10: GOTO +4 -> bci 14; bci 13: NOP; bci 14: GOTO -14 -> bci 0
        let mut code_branch_spin = vec![OP_ICONST_M1];
        emit_branch_i16(&mut code_branch_spin, OP_IFEQ, 12);
        code_branch_spin.push(OP_ACONST_NULL);
        emit_u16_op(&mut code_branch_spin, OP_INVOKEINTERFACE, lock_ref);
        code_branch_spin.push(1);
        code_branch_spin.push(0);
        emit_branch_i16(&mut code_branch_spin, OP_GOTO, 4);
        code_branch_spin.push(OP_NOP);
        emit_branch_i16(&mut code_branch_spin, OP_GOTO, -14);

        let bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/Loops",
            Some("java/lang/Object"),
            &[],
            &[],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "a",
                    descriptor: "()V",
                    code: Some(code_a),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "b",
                    descriptor: "()V",
                    code: Some(code_b),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "branchSpin",
                    descriptor: "()V",
                    code: Some(code_branch_spin),
                },
            ],
            cp,
        );

        let summary = compute_classpath_summary(&[parse_class(&bytes).unwrap()], [5u8; 32]).unwrap();
        let m_a = find_method(&summary, "pkg/Loops", "a");
        let m_b = find_method(&summary, "pkg/Loops", "b");
        assert_ne!(m_a.flags & FLAG_HAS_SYNC, 0);
        assert_eq!(m_a.flags & FLAG_HAS_YIELD_FREE_LOOP, 0);
        assert_eq!(m_b.flags & FLAG_HAS_YIELD_FREE_LOOP, 0);

        let m_spin = find_method(&summary, "pkg/Loops", "branchSpin");
        assert_ne!(m_spin.flags & FLAG_HAS_YIELD_FREE_LOOP, 0);
    }

    #[test]
    fn cs07_instance_lambda_receiver_this_escape_and_open_world_jdk_interface() {
        // Host.<init> captures `this` via instance method ref `this::leakMe` (REF_invokeVirtual = 5).
        let mut cp_host = MiniCp::new();
        let obj_init = cp_host.methodref("java/lang/Object", "<init>", "()V");
        let host_val = cp_host.fieldref("pkg/Host", "val", "I");
        let host_leaked = cp_host.fieldref("pkg/Host", "leaked", "Lpkg/Host;");
        let host_leak_me = cp_host.methodref("pkg/Host", "leakMe", "()V");
        let bsm_meta = cp_host.methodref(
            "java/lang/invoke/LambdaMetafactory",
            "metafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;",
        );
        let bsm_mh = cp_host.method_handle(6, bsm_meta);
        let mt_void = cp_host.method_type("()V");
        let impl_mh = cp_host.method_handle(5, host_leak_me); // REF_invokeVirtual = 5
        let indy_cp = cp_host.invoke_dynamic(0, "run", "(Lpkg/Host;)Ljava/lang/Runnable;");

        let mut leak_me_code = vec![OP_ALOAD_0];
        emit_u16_op(&mut leak_me_code, OP_PUTSTATIC, host_leaked);
        leak_me_code.push(OP_RETURN);

        let mut host_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut host_init, OP_INVOKESPECIAL, obj_init);
        host_init.push(OP_ALOAD_0);
        host_init.push(OP_ICONST_M1);
        emit_u16_op(&mut host_init, OP_PUTFIELD, host_val);
        host_init.push(OP_ALOAD_0);
        host_init.push(OP_INVOKEDYNAMIC);
        host_init.extend_from_slice(&indy_cp.to_be_bytes());
        host_init.extend_from_slice(&0u16.to_be_bytes());
        host_init.push(OP_POP);
        host_init.push(OP_RETURN);

        let host_bytes = build_test_class_with_bsm(
            ACC_PUBLIC,
            "pkg/Host",
            Some("java/lang/Object"),
            &[],
            &[
                MiniField {
                    access_flags: ACC_PUBLIC,
                    name: "val",
                    descriptor: "I",
                },
                MiniField {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "leaked",
                    descriptor: "Lpkg/Host;",
                },
            ],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "leakMe",
                    descriptor: "()V",
                    code: Some(leak_me_code),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "<init>",
                    descriptor: "()V",
                    code: Some(host_init),
                },
            ],
            &[(bsm_mh, vec![mt_void, impl_mh, mt_void])],
            cp_host,
        );

        // PureConcat.<init> uses StringConcatFactory and must NOT escape `this`.
        let mut cp_cat = MiniCp::new();
        let cat_obj_init = cp_cat.methodref("java/lang/Object", "<init>", "()V");
        let cat_k = cp_cat.fieldref("pkg/PureConcat", "k", "I");
        let bsm_cat_ref = cp_cat.methodref(
            "java/lang/invoke/StringConcatFactory",
            "makeConcatWithConstants",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/invoke/CallSite;",
        );
        let bsm_cat_mh = cp_cat.method_handle(6, bsm_cat_ref);
        let cat_indy = cp_cat.invoke_dynamic(0, "makeConcatWithConstants", "(Lpkg/PureConcat;)Ljava/lang/String;");
        let mut cat_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut cat_init, OP_INVOKESPECIAL, cat_obj_init);
        cat_init.push(OP_ALOAD_0);
        cat_init.push(OP_ICONST_M1);
        emit_u16_op(&mut cat_init, OP_PUTFIELD, cat_k);
        cat_init.push(OP_ALOAD_0);
        cat_init.push(OP_INVOKEDYNAMIC);
        cat_init.extend_from_slice(&cat_indy.to_be_bytes());
        cat_init.extend_from_slice(&0u16.to_be_bytes());
        cat_init.push(OP_POP);
        cat_init.push(OP_RETURN);

        let cat_bytes = build_test_class_with_bsm(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/PureConcat",
            Some("java/lang/Object"),
            &[],
            &[MiniField {
                access_flags: ACC_PUBLIC,
                name: "k",
                descriptor: "I",
            }],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "<init>",
                descriptor: "()V",
                code: Some(cat_init),
            }],
            &[(bsm_cat_mh, vec![])],
            cp_cat,
        );

        // MyExec implements java/util/concurrent/Executor with empty body,
        // yet calling Executor.execute must still apply open-world JDK Executor classification.
        let my_exec_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/MyExec",
            Some("java/lang/Object"),
            &["java/util/concurrent/Executor"],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "execute",
                descriptor: "(Ljava/lang/Runnable;)V",
                code: Some(vec![OP_RETURN]),
            }],
            MiniCp::new(),
        );
        let mut cp_caller = MiniCp::new();
        let exec_m = cp_caller.interface_methodref(
            "java/util/concurrent/Executor",
            "execute",
            "(Ljava/lang/Runnable;)V",
        );
        let mut run_code = vec![OP_ALOAD_0, OP_ACONST_NULL];
        emit_u16_op(&mut run_code, OP_INVOKEINTERFACE, exec_m);
        run_code.push(2);
        run_code.push(0);
        run_code.push(OP_RETURN);
        let caller_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/ExecCaller",
            Some("java/lang/Object"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC | ACC_STATIC,
                name: "run",
                descriptor: "(Ljava/util/concurrent/Executor;)V",
                code: Some(run_code),
            }],
            cp_caller,
        );

        let views = vec![
            parse_class(&host_bytes).unwrap(),
            parse_class(&cat_bytes).unwrap(),
            parse_class(&my_exec_bytes).unwrap(),
            parse_class(&caller_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [6u8; 32]).unwrap();
        let ef_set: BTreeMap<(String, String), u8> = summary
            .effectively_final_fields
            .iter()
            .map(|f| ((f.owner.clone(), f.name.clone()), f.ef_flags))
            .collect();

        assert!(!ef_set.contains_key(&("pkg/Host".into(), "val".into())));
        assert_eq!(
            ef_set.get(&("pkg/PureConcat".into(), "k".into())),
            Some(&EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED)
        );

        let m_exec_caller = find_method(&summary, "pkg/ExecCaller", "run");
        assert_ne!(m_exec_caller.flags & FLAG_HAS_SYNC, 0);
        assert_ne!(m_exec_caller.flags & FLAG_WRITES_SHARED, 0);
    }

    #[test]
    fn cha01_identity_call_escape_prevents_false_returns_fresh_and_this_escape() {
        const OP_ASTORE_1: u8 = 0x4C;
        const OP_ALOAD_2: u8 = 0x2C;
        const OP_ASTORE_2: u8 = 0x4D;

        let mut cp = MiniCp::new();
        let box_cls = cp.class("pkg/IdEsc");
        let obj_init = cp.methodref("java/lang/Object", "<init>", "()V");
        let leaked_f = cp.fieldref("pkg/IdEsc", "leaked", "Ljava/lang/Object;");
        let id_m = cp.methodref("pkg/IdEsc", "id", "(Ljava/lang/Object;)Ljava/lang/Object;");
        let wrap_id_m = cp.methodref(
            "pkg/IdEsc",
            "wrapId",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
        );
        let wide_id_m = cp.methodref(
            "pkg/IdEsc",
            "wideId",
            "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
        );
        let req_non_null = cp.methodref(
            "java/util/Objects",
            "requireNonNull",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
        );

        // id(Object x) -> return x
        let code_id = vec![OP_ALOAD_0, OP_ARETURN];

        // wrapId(Object x) -> return id(id(x))
        let mut code_wrap_id = vec![OP_ALOAD_0];
        emit_u16_op(&mut code_wrap_id, OP_INVOKESTATIC, id_m);
        emit_u16_op(&mut code_wrap_id, OP_INVOKESTATIC, id_m);
        code_wrap_id.push(OP_ARETURN);

        // wideId(10 Object params) -> return param 9 (slot 9)
        let code_wide_id = vec![OP_ALOAD, 9, OP_ARETURN];

        // publishViaId(): x = new; y = id(x); leaked = y; return x (must NOT be RETURNS_FRESH)
        let mut code_pub_id = Vec::new();
        emit_u16_op(&mut code_pub_id, OP_NEW, box_cls);
        code_pub_id.push(OP_DUP);
        emit_u16_op(&mut code_pub_id, OP_INVOKESPECIAL, obj_init);
        code_pub_id.push(OP_ASTORE_1);
        code_pub_id.push(OP_ALOAD_1);
        emit_u16_op(&mut code_pub_id, OP_INVOKESTATIC, id_m);
        code_pub_id.push(OP_ASTORE_2);
        code_pub_id.push(OP_ALOAD_2);
        emit_u16_op(&mut code_pub_id, OP_PUTSTATIC, leaked_f);
        code_pub_id.push(OP_ALOAD_1);
        code_pub_id.push(OP_ARETURN);

        // publishViaChainedWrapId(): x = new; y = wrapId(x); leaked = y; return x
        let mut code_pub_wrap = Vec::new();
        emit_u16_op(&mut code_pub_wrap, OP_NEW, box_cls);
        code_pub_wrap.push(OP_DUP);
        emit_u16_op(&mut code_pub_wrap, OP_INVOKESPECIAL, obj_init);
        code_pub_wrap.push(OP_ASTORE_1);
        code_pub_wrap.push(OP_ALOAD_1);
        emit_u16_op(&mut code_pub_wrap, OP_INVOKESTATIC, wrap_id_m);
        emit_u16_op(&mut code_pub_wrap, OP_PUTSTATIC, leaked_f);
        code_pub_wrap.push(OP_ALOAD_1);
        code_pub_wrap.push(OP_ARETURN);

        // publishViaWideParam(): x = new; y = wideId(null..null, x); leaked = y; return x
        let mut code_pub_wide = Vec::new();
        emit_u16_op(&mut code_pub_wide, OP_NEW, box_cls);
        code_pub_wide.push(OP_DUP);
        emit_u16_op(&mut code_pub_wide, OP_INVOKESPECIAL, obj_init);
        code_pub_wide.push(OP_ASTORE_1);
        for _ in 0..9 {
            code_pub_wide.push(OP_ACONST_NULL);
        }
        code_pub_wide.push(OP_ALOAD_1);
        emit_u16_op(&mut code_pub_wide, OP_INVOKESTATIC, wide_id_m);
        emit_u16_op(&mut code_pub_wide, OP_PUTSTATIC, leaked_f);
        code_pub_wide.push(OP_ALOAD_1);
        code_pub_wide.push(OP_ARETURN);

        // publishViaExternal(): x = new; y = Objects.requireNonNull(x); leaked = y; return x
        let mut code_pub_ext = Vec::new();
        emit_u16_op(&mut code_pub_ext, OP_NEW, box_cls);
        code_pub_ext.push(OP_DUP);
        emit_u16_op(&mut code_pub_ext, OP_INVOKESPECIAL, obj_init);
        code_pub_ext.push(OP_ASTORE_1);
        code_pub_ext.push(OP_ALOAD_1);
        emit_u16_op(&mut code_pub_ext, OP_INVOKESTATIC, req_non_null);
        emit_u16_op(&mut code_pub_ext, OP_PUTSTATIC, leaked_f);
        code_pub_ext.push(OP_ALOAD_1);
        code_pub_ext.push(OP_ARETURN);

        // unescapedId(): x = new; _ = id(x); return x (MUST still be RETURNS_FRESH)
        let mut code_clean = Vec::new();
        emit_u16_op(&mut code_clean, OP_NEW, box_cls);
        code_clean.push(OP_DUP);
        emit_u16_op(&mut code_clean, OP_INVOKESPECIAL, obj_init);
        code_clean.push(OP_ASTORE_1);
        code_clean.push(OP_ALOAD_1);
        emit_u16_op(&mut code_clean, OP_INVOKESTATIC, id_m);
        code_clean.push(OP_POP);
        code_clean.push(OP_ALOAD_1);
        code_clean.push(OP_ARETURN);

        let id_esc_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/IdEsc",
            Some("java/lang/Object"),
            &[],
            &[MiniField {
                access_flags: ACC_PUBLIC | ACC_STATIC,
                name: "leaked",
                descriptor: "Ljava/lang/Object;",
            }],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "id",
                    descriptor: "(Ljava/lang/Object;)Ljava/lang/Object;",
                    code: Some(code_id),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "wrapId",
                    descriptor: "(Ljava/lang/Object;)Ljava/lang/Object;",
                    code: Some(code_wrap_id),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "wideId",
                    descriptor: "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
                    code: Some(code_wide_id),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "publishViaId",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(code_pub_id),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "publishViaChainedWrapId",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(code_pub_wrap),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "publishViaWideParam",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(code_pub_wide),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "publishViaExternal",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(code_pub_ext),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "unescapedId",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(code_clean),
                },
            ],
            cp,
        );

        // SelfEscaper.<init>() writes `this.f = -1` and leaks `id(this)`.
        let mut cp_self = MiniCp::new();
        let self_obj_init = cp_self.methodref("java/lang/Object", "<init>", "()V");
        let self_f = cp_self.fieldref("pkg/SelfEscaper", "f", "I");
        let self_id = cp_self.methodref("pkg/IdEsc", "id", "(Ljava/lang/Object;)Ljava/lang/Object;");
        let self_leaked = cp_self.fieldref("pkg/IdEsc", "leaked", "Ljava/lang/Object;");
        let mut self_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut self_init, OP_INVOKESPECIAL, self_obj_init);
        self_init.push(OP_ALOAD_0);
        self_init.push(OP_ICONST_M1);
        emit_u16_op(&mut self_init, OP_PUTFIELD, self_f);
        self_init.push(OP_ALOAD_0);
        emit_u16_op(&mut self_init, OP_INVOKESTATIC, self_id);
        emit_u16_op(&mut self_init, OP_PUTSTATIC, self_leaked);
        self_init.push(OP_RETURN);
        let self_escaper_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/SelfEscaper",
            Some("java/lang/Object"),
            &[],
            &[MiniField {
                access_flags: ACC_PUBLIC,
                name: "f",
                descriptor: "I",
            }],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "<init>",
                descriptor: "()V",
                code: Some(self_init),
            }],
            cp_self,
        );

        // SelfReturner.retThis() returns `this`; <init>() leaks `this.retThis()`.
        let mut cp_ret = MiniCp::new();
        let ret_obj_init = cp_ret.methodref("java/lang/Object", "<init>", "()V");
        let ret_g = cp_ret.fieldref("pkg/SelfReturner", "g", "I");
        let ret_this_m = cp_ret.methodref("pkg/SelfReturner", "retThis", "()Lpkg/SelfReturner;");
        let ret_leaked = cp_ret.fieldref("pkg/IdEsc", "leaked", "Ljava/lang/Object;");
        let mut ret_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut ret_init, OP_INVOKESPECIAL, ret_obj_init);
        ret_init.push(OP_ALOAD_0);
        ret_init.push(OP_ICONST_M1);
        emit_u16_op(&mut ret_init, OP_PUTFIELD, ret_g);
        ret_init.push(OP_ALOAD_0);
        emit_u16_op(&mut ret_init, OP_INVOKEVIRTUAL, ret_this_m);
        emit_u16_op(&mut ret_init, OP_PUTSTATIC, ret_leaked);
        ret_init.push(OP_RETURN);
        let ret_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/SelfReturner",
            Some("java/lang/Object"),
            &[],
            &[MiniField {
                access_flags: ACC_PUBLIC,
                name: "g",
                descriptor: "I",
            }],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "retThis",
                    descriptor: "()Lpkg/SelfReturner;",
                    code: Some(vec![OP_ALOAD_0, OP_ARETURN]),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "<init>",
                    descriptor: "()V",
                    code: Some(ret_init),
                },
            ],
            cp_ret,
        );

        let views = vec![
            parse_class(&id_esc_bytes).unwrap(),
            parse_class(&self_escaper_bytes).unwrap(),
            parse_class(&ret_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [11u8; 32]).unwrap();

        assert_eq!(find_method(&summary, "pkg/IdEsc", "publishViaId").flags & FLAG_RETURNS_FRESH, 0);
        assert_eq!(find_method(&summary, "pkg/IdEsc", "publishViaChainedWrapId").flags & FLAG_RETURNS_FRESH, 0);
        assert_eq!(find_method(&summary, "pkg/IdEsc", "publishViaWideParam").flags & FLAG_RETURNS_FRESH, 0);
        assert_eq!(find_method(&summary, "pkg/IdEsc", "publishViaExternal").flags & FLAG_RETURNS_FRESH, 0);
        assert_ne!(find_method(&summary, "pkg/IdEsc", "unescapedId").flags & FLAG_RETURNS_FRESH, 0);

        let ef_owners: BTreeSet<(String, String)> = summary
            .effectively_final_fields
            .iter()
            .map(|f| (f.owner.clone(), f.name.clone()))
            .collect();
        assert!(!ef_owners.contains(&("pkg/SelfEscaper".into(), "f".into())));
        assert!(!ef_owners.contains(&("pkg/SelfReturner".into(), "g".into())));
    }

    #[test]
    fn cha02_maximally_specific_superinterface_and_multi_candidate_dispatch() {
        // SuperIface.m() is pure; SubIface extends SuperIface and overrides m() writing a static field.
        // Impl lists [SuperIface, SubIface] in that order and does not override m().
        let super_iface_bytes = build_test_class(
            ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT,
            "pkg/SuperIface",
            Some("java/lang/Object"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "m",
                descriptor: "()V",
                code: Some(vec![OP_RETURN]),
            }],
            MiniCp::new(),
        );

        let mut cp_sub_iface = MiniCp::new();
        let shared_f = cp_sub_iface.fieldref("pkg/SubIface", "shared", "I");
        let mut sub_m_code = vec![OP_ICONST_M1];
        emit_u16_op(&mut sub_m_code, OP_PUTSTATIC, shared_f);
        sub_m_code.push(OP_RETURN);
        let sub_iface_bytes = build_test_class(
            ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT,
            "pkg/SubIface",
            Some("java/lang/Object"),
            &["pkg/SuperIface"],
            &[MiniField {
                access_flags: ACC_PUBLIC | ACC_STATIC,
                name: "shared",
                descriptor: "I",
            }],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "m",
                descriptor: "()V",
                code: Some(sub_m_code),
            }],
            cp_sub_iface,
        );

        let impl_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/Impl",
            Some("java/lang/Object"),
            &["pkg/SuperIface", "pkg/SubIface"],
            &[],
            &[],
            MiniCp::new(),
        );

        // Two unrelated interfaces IfaceA (pure) and IfaceB (synchronized) both defining `work()V`,
        // combined by MultiSub without overriding `work()V`.
        let iface_a_bytes = build_test_class(
            ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT,
            "pkg/IfaceA",
            Some("java/lang/Object"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "work",
                descriptor: "()V",
                code: Some(vec![OP_RETURN]),
            }],
            MiniCp::new(),
        );
        let iface_b_bytes = build_test_class(
            ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT,
            "pkg/IfaceB",
            Some("java/lang/Object"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC | ACC_SYNCHRONIZED,
                name: "work",
                descriptor: "()V",
                code: Some(vec![OP_RETURN]),
            }],
            MiniCp::new(),
        );
        let multi_sub_bytes = build_test_class(
            ACC_PUBLIC | ACC_ABSTRACT,
            "pkg/MultiSub",
            Some("java/lang/Object"),
            &["pkg/IfaceA", "pkg/IfaceB"],
            &[],
            &[],
            MiniCp::new(),
        );

        let mut cp_caller = MiniCp::new();
        let impl_m = cp_caller.methodref("pkg/Impl", "m", "()V");
        let multi_work = cp_caller.methodref("pkg/MultiSub", "work", "()V");
        let mut call_impl_code = vec![OP_ALOAD_0];
        emit_u16_op(&mut call_impl_code, OP_INVOKEVIRTUAL, impl_m);
        call_impl_code.push(OP_RETURN);
        let mut call_multi_code = vec![OP_ALOAD_0];
        emit_u16_op(&mut call_multi_code, OP_INVOKEVIRTUAL, multi_work);
        call_multi_code.push(OP_RETURN);
        let caller_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/Cha02Caller",
            Some("java/lang/Object"),
            &[],
            &[],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "callImpl",
                    descriptor: "(Lpkg/Impl;)V",
                    code: Some(call_impl_code),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "callMulti",
                    descriptor: "(Lpkg/MultiSub;)V",
                    code: Some(call_multi_code),
                },
            ],
            cp_caller,
        );

        let views = vec![
            parse_class(&super_iface_bytes).unwrap(),
            parse_class(&sub_iface_bytes).unwrap(),
            parse_class(&impl_bytes).unwrap(),
            parse_class(&iface_a_bytes).unwrap(),
            parse_class(&iface_b_bytes).unwrap(),
            parse_class(&multi_sub_bytes).unwrap(),
            parse_class(&caller_bytes).unwrap(),
        ];
        let h = build_hierarchy(&views);
        let mut defined = BTreeSet::new();
        for (cls, m) in [
            ("pkg/SuperIface", "m"),
            ("pkg/SubIface", "m"),
            ("pkg/IfaceA", "work"),
            ("pkg/IfaceB", "work"),
        ] {
            defined.insert(MethodId {
                class_name: cls.to_owned(),
                method_name: m.to_owned(),
                descriptor: "()V".to_owned(),
            });
        }

        assert_eq!(
            h.resolve_virtual_targets("pkg/Impl", "m", "()V", &defined),
            vec![MethodId {
                class_name: "pkg/SubIface".into(),
                method_name: "m".into(),
                descriptor: "()V".into(),
            }]
        );
        assert_eq!(
            h.resolve_virtual_targets("pkg/MultiSub", "work", "()V", &defined),
            vec![
                MethodId {
                    class_name: "pkg/IfaceA".into(),
                    method_name: "work".into(),
                    descriptor: "()V".into(),
                },
                MethodId {
                    class_name: "pkg/IfaceB".into(),
                    method_name: "work".into(),
                    descriptor: "()V".into(),
                },
            ]
        );

        let summary = compute_classpath_summary(&views, [12u8; 32]).unwrap();
        assert_ne!(
            find_method(&summary, "pkg/Cha02Caller", "callImpl").flags & FLAG_WRITES_SHARED,
            0
        );
        assert_ne!(
            find_method(&summary, "pkg/Cha02Caller", "callMulti").flags & FLAG_HAS_SYNC,
            0
        );
    }

    #[test]
    fn cha03_object_methods_record_bootstrap_resolves_components_via_cha() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        fn add_record_object_methods(b: &mut ClassBuilder, rec_internal: &str) {
            let bsm_ref = b.add_methodref(
                "java/lang/runtime/ObjectMethods",
                "bootstrap",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/TypeDescriptor;Ljava/lang/Class;Ljava/lang/String;[Ljava/lang/invoke/MethodHandle;)Ljava/lang/Object;",
            );
            let bsm_mh = b.add_method_handle(6, bsm_ref);
            let bsm_idx = b.add_bootstrap_method(bsm_mh, Vec::new());

            let ts_indy = b.add_invoke_dynamic(
                bsm_idx,
                "toString",
                &format!("(L{rec_internal};)Ljava/lang/String;"),
            );
            let mut ts_code = vec![OP_ALOAD_0, OP_INVOKEDYNAMIC];
            ts_code.extend_from_slice(&ts_indy.to_be_bytes());
            ts_code.extend_from_slice(&[0, 0, OP_ARETURN]);
            b.add_method(ACC_PUBLIC | ACC_FINAL, "toString", "()Ljava/lang/String;", Some(ts_code));

            let eq_indy = b.add_invoke_dynamic(
                bsm_idx,
                "equals",
                &format!("(L{rec_internal};Ljava/lang/Object;)Z"),
            );
            let mut eq_code = vec![OP_ALOAD_0, OP_ALOAD_1, OP_INVOKEDYNAMIC];
            eq_code.extend_from_slice(&eq_indy.to_be_bytes());
            eq_code.extend_from_slice(&[0, 0, 0xAC]); // ireturn
            b.add_method(ACC_PUBLIC | ACC_FINAL, "equals", "(Ljava/lang/Object;)Z", Some(eq_code));

            let hc_indy = b.add_invoke_dynamic(
                bsm_idx,
                "hashCode",
                &format!("(L{rec_internal};)I"),
            );
            let mut hc_code = vec![OP_ALOAD_0, OP_INVOKEDYNAMIC];
            hc_code.extend_from_slice(&hc_indy.to_be_bytes());
            hc_code.extend_from_slice(&[0, 0, 0xAC]); // ireturn
            b.add_method(ACC_PUBLIC | ACC_FINAL, "hashCode", "()I", Some(hc_code));
        }

        // PureLeaf (final, inherits Object methods cleanly).
        let mut pure_leaf = ClassBuilder::new("pkg/PureLeaf");
        pure_leaf.access_flags(ACC_PUBLIC | ACC_FINAL);
        let pure_leaf_bytes = pure_leaf.build();

        // PureRecord(int n, String s, PureLeaf leaf) -> all ObjectMethods calls must stay pure.
        let mut pure_rec = ClassBuilder::new("pkg/PureRecord");
        pure_rec
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("java/lang/Record"))
            .add_record_component("n", "I", Vec::new())
            .add_record_component("s", "Ljava/lang/String;", Vec::new())
            .add_record_component("leaf", "Lpkg/PureLeaf;", Vec::new());
        add_record_object_methods(&mut pure_rec, "pkg/PureRecord");
        let pure_rec_bytes = pure_rec.build();

        // ImpureComp: toString() writes shared; equals(Object) leaks arg0; hashCode() is pure.
        let mut cp_imp = MiniCp::new();
        let imp_shared = cp_imp.fieldref("pkg/ImpureComp", "shared", "I");
        let imp_leaked = cp_imp.fieldref("pkg/ImpureComp", "leaked", "Ljava/lang/Object;");
        let mut imp_ts = vec![OP_ICONST_M1];
        emit_u16_op(&mut imp_ts, OP_PUTSTATIC, imp_shared);
        imp_ts.push(OP_ACONST_NULL);
        imp_ts.push(OP_ARETURN);
        let mut imp_eq = vec![OP_ALOAD_1];
        emit_u16_op(&mut imp_eq, OP_PUTSTATIC, imp_leaked);
        imp_eq.push(OP_ICONST_M1);
        imp_eq.push(0xAC); // ireturn
        let imp_hc = vec![OP_ICONST_M1, 0xAC];
        let imp_comp_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/ImpureComp",
            Some("java/lang/Object"),
            &[],
            &[
                MiniField {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "shared",
                    descriptor: "I",
                },
                MiniField {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "leaked",
                    descriptor: "Ljava/lang/Object;",
                },
            ],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "toString",
                    descriptor: "()Ljava/lang/String;",
                    code: Some(imp_ts),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "equals",
                    descriptor: "(Ljava/lang/Object;)Z",
                    code: Some(imp_eq),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "hashCode",
                    descriptor: "()I",
                    code: Some(imp_hc),
                },
            ],
            cp_imp,
        );

        let mut imp_rec = ClassBuilder::new("pkg/ImpureCompRecord");
        imp_rec
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("java/lang/Record"))
            .add_record_component("comp", "Lpkg/ImpureComp;", Vec::new());
        add_record_object_methods(&mut imp_rec, "pkg/ImpureCompRecord");
        let imp_rec_bytes = imp_rec.build();

        // ObjectCompRecord(Object o) -> conservative external/impure effects.
        let mut obj_rec = ClassBuilder::new("pkg/ObjectCompRecord");
        obj_rec
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("java/lang/Record"))
            .add_record_component("o", "Ljava/lang/Object;", Vec::new());
        add_record_object_methods(&mut obj_rec, "pkg/ObjectCompRecord");
        let obj_rec_bytes = obj_rec.build();

        // UnresolvedCompRecord(ext/Missing m) -> conservative external/impure effects.
        let mut unres_rec = ClassBuilder::new("pkg/UnresolvedCompRecord");
        unres_rec
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("java/lang/Record"))
            .add_record_component("m", "Lext/Missing;", Vec::new());
        add_record_object_methods(&mut unres_rec, "pkg/UnresolvedCompRecord");
        let unres_rec_bytes = unres_rec.build();

        // OpenIfaceRecord(pkg/OpenIface i) where OpenIface has no concrete impls -> conservative effects.
        let mut open_iface = ClassBuilder::new("pkg/OpenIface");
        open_iface.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        let open_iface_bytes = open_iface.build();
        let mut iface_rec = ClassBuilder::new("pkg/OpenIfaceRecord");
        iface_rec
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("java/lang/Record"))
            .add_record_component("i", "Lpkg/OpenIface;", Vec::new());
        add_record_object_methods(&mut iface_rec, "pkg/OpenIfaceRecord");
        let iface_rec_bytes = iface_rec.build();

        let views = vec![
            parse_class(&pure_leaf_bytes).unwrap(),
            parse_class(&pure_rec_bytes).unwrap(),
            parse_class(&imp_comp_bytes).unwrap(),
            parse_class(&imp_rec_bytes).unwrap(),
            parse_class(&obj_rec_bytes).unwrap(),
            parse_class(&unres_rec_bytes).unwrap(),
            parse_class(&open_iface_bytes).unwrap(),
            parse_class(&iface_rec_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [13u8; 32]).unwrap();

        assert!(is_pure_method_flags(find_method(&summary, "pkg/PureRecord", "toString").flags));
        assert!(is_pure_method_flags(find_method(&summary, "pkg/PureRecord", "equals").flags));
        assert!(is_pure_method_flags(find_method(&summary, "pkg/PureRecord", "hashCode").flags));

        let imp_ts_m = find_method(&summary, "pkg/ImpureCompRecord", "toString");
        assert_ne!(imp_ts_m.flags & FLAG_WRITES_SHARED, 0);
        let imp_eq_m = find_method(&summary, "pkg/ImpureCompRecord", "equals");
        assert_ne!(imp_eq_m.flags & FLAG_WRITES_SHARED, 0);
        assert_ne!(imp_eq_m.flags & 0x0040, 0, "equals arg 0 must escape");
        assert!(is_pure_method_flags(find_method(&summary, "pkg/ImpureCompRecord", "hashCode").flags));

        for rec in [
            "pkg/ObjectCompRecord",
            "pkg/UnresolvedCompRecord",
            "pkg/OpenIfaceRecord",
        ] {
            for m in ["toString", "equals", "hashCode"] {
                let entry = find_method(&summary, rec, m);
                assert_ne!(entry.flags & FLAG_READS_SHARED, 0, "{rec}.{m}");
                assert_ne!(entry.flags & FLAG_WRITES_SHARED, 0, "{rec}.{m}");
            }
        }
    }

    #[test]
    fn cha01_nested_identity_calls_propagate_alloc_and_param_escapes_backward() {
        const OP_ASTORE_1: u8 = 0x4C;

        let mut cp = MiniCp::new();
        let cls_idx = cp.class("pkg/NestedId");
        let obj_init = cp.methodref("java/lang/Object", "<init>", "()V");
        let leaked_f = cp.fieldref("pkg/NestedId", "leaked", "Ljava/lang/Object;");
        let id_m = cp.methodref("pkg/NestedId", "id", "(Ljava/lang/Object;)Ljava/lang/Object;");
        let field_f = cp.fieldref("pkg/NestedId", "f", "I");

        // id(Object x) -> return x
        let code_id = vec![OP_ALOAD_0, OP_ARETURN];

        // publishNested(): x = new; leaked = id(id(x)); return x
        let mut code_pub_nested = Vec::new();
        emit_u16_op(&mut code_pub_nested, OP_NEW, cls_idx);
        code_pub_nested.push(OP_DUP);
        emit_u16_op(&mut code_pub_nested, OP_INVOKESPECIAL, obj_init);
        code_pub_nested.push(OP_ASTORE_1);
        code_pub_nested.push(OP_ALOAD_1);
        emit_u16_op(&mut code_pub_nested, OP_INVOKESTATIC, id_m);
        emit_u16_op(&mut code_pub_nested, OP_INVOKESTATIC, id_m);
        emit_u16_op(&mut code_pub_nested, OP_PUTSTATIC, leaked_f);
        code_pub_nested.push(OP_ALOAD_1);
        code_pub_nested.push(OP_ARETURN);

        // leakParamNested(Object p): leaked = id(id(p))
        let mut code_leak_param = vec![OP_ALOAD_0];
        emit_u16_op(&mut code_leak_param, OP_INVOKESTATIC, id_m);
        emit_u16_op(&mut code_leak_param, OP_INVOKESTATIC, id_m);
        emit_u16_op(&mut code_leak_param, OP_PUTSTATIC, leaked_f);
        code_leak_param.push(OP_RETURN);

        // <init>(): super(); this.f = -1; leaked = id(id(this))
        let mut code_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut code_init, OP_INVOKESPECIAL, obj_init);
        code_init.push(OP_ALOAD_0);
        code_init.push(OP_ICONST_M1);
        emit_u16_op(&mut code_init, OP_PUTFIELD, field_f);
        code_init.push(OP_ALOAD_0);
        emit_u16_op(&mut code_init, OP_INVOKESTATIC, id_m);
        emit_u16_op(&mut code_init, OP_INVOKESTATIC, id_m);
        emit_u16_op(&mut code_init, OP_PUTSTATIC, leaked_f);
        code_init.push(OP_RETURN);

        let bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/NestedId",
            Some("java/lang/Object"),
            &[],
            &[
                MiniField {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "leaked",
                    descriptor: "Ljava/lang/Object;",
                },
                MiniField {
                    access_flags: ACC_PUBLIC,
                    name: "f",
                    descriptor: "I",
                },
            ],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "id",
                    descriptor: "(Ljava/lang/Object;)Ljava/lang/Object;",
                    code: Some(code_id),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "publishNested",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(code_pub_nested),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "leakParamNested",
                    descriptor: "(Ljava/lang/Object;)V",
                    code: Some(code_leak_param),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "<init>",
                    descriptor: "()V",
                    code: Some(code_init),
                },
            ],
            cp,
        );

        let views = vec![parse_class(&bytes).unwrap()];
        let summary = compute_classpath_summary(&views, [21u8; 32]).unwrap();

        assert_eq!(
            find_method(&summary, "pkg/NestedId", "publishNested").flags & FLAG_RETURNS_FRESH,
            0,
            "nested id(id(x)) published to static must prevent FLAG_RETURNS_FRESH"
        );
        assert_ne!(
            find_method(&summary, "pkg/NestedId", "leakParamNested").flags & 0x0040,
            0,
            "nested id(id(p)) published to static must escape arg 0"
        );
        assert!(
            !summary
                .effectively_final_fields
                .iter()
                .any(|f| f.owner == "pkg/NestedId" && f.name == "f"),
            "nested id(id(this)) published to static must escape this in <init>"
        );
    }

    #[test]
    fn cha02_native_methods_escape_ref_params_receiver_and_alias_returns() {
        const OP_ASTORE_1: u8 = 0x4C;
        const OP_ILOAD_0: u8 = 0x1A;

        let mut cp_host = MiniCp::new();
        let host_cls = cp_host.class("pkg/NativeHost");
        let obj_init = cp_host.methodref("java/lang/Object", "<init>", "()V");
        let host_f = cp_host.fieldref("pkg/NativeHost", "f", "I");
        let native_pass = cp_host.methodref(
            "pkg/NativeHost",
            "nativePass",
            "(ILjava/lang/Object;[Ljava/lang/String;)Ljava/lang/Object;",
        );
        let native_inst = cp_host.methodref(
            "pkg/NativeHost",
            "nativeInst",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
        );

        // <init>(): super(); this.f = -1; this.nativeInst(null);
        let mut init_code = vec![OP_ALOAD_0];
        emit_u16_op(&mut init_code, OP_INVOKESPECIAL, obj_init);
        init_code.push(OP_ALOAD_0);
        init_code.push(OP_ICONST_M1);
        emit_u16_op(&mut init_code, OP_PUTFIELD, host_f);
        init_code.push(OP_ALOAD_0);
        init_code.push(OP_ACONST_NULL);
        emit_u16_op(&mut init_code, OP_INVOKEVIRTUAL, native_inst);
        init_code.push(OP_POP);
        init_code.push(OP_RETURN);

        // callerEscapesNew(): x = new; nativePass(1, x, null); return x
        let mut code_esc_new = Vec::new();
        emit_u16_op(&mut code_esc_new, OP_NEW, host_cls);
        code_esc_new.push(OP_DUP);
        emit_u16_op(&mut code_esc_new, OP_INVOKESPECIAL, obj_init);
        code_esc_new.push(OP_ASTORE_1);
        code_esc_new.push(OP_ICONST_M1);
        code_esc_new.push(OP_ALOAD_1);
        code_esc_new.push(OP_ACONST_NULL);
        emit_u16_op(&mut code_esc_new, OP_INVOKESTATIC, native_pass);
        code_esc_new.push(OP_POP);
        code_esc_new.push(OP_ALOAD_1);
        code_esc_new.push(OP_ARETURN);

        // callerReturnsNative(): x = new; return nativePass(1, x, null)
        let mut code_ret_nat = Vec::new();
        emit_u16_op(&mut code_ret_nat, OP_NEW, host_cls);
        code_ret_nat.push(OP_DUP);
        emit_u16_op(&mut code_ret_nat, OP_INVOKESPECIAL, obj_init);
        code_ret_nat.push(OP_ASTORE_1);
        code_ret_nat.push(OP_ICONST_M1);
        code_ret_nat.push(OP_ALOAD_1);
        code_ret_nat.push(OP_ACONST_NULL);
        emit_u16_op(&mut code_ret_nat, OP_INVOKESTATIC, native_pass);
        code_ret_nat.push(OP_ARETURN);

        // callerParamEscape(Object p): nativePass(1, p, null)
        let mut code_param_esc = vec![OP_ICONST_M1, OP_ALOAD_0, OP_ACONST_NULL];
        emit_u16_op(&mut code_param_esc, OP_INVOKESTATIC, native_pass);
        code_param_esc.push(OP_POP);
        code_param_esc.push(OP_RETURN);

        // callerPrimOnly(int k): nativePass(k, null, null) -> prim param 0 must NOT escape
        let mut code_prim = vec![OP_ILOAD_0, OP_ACONST_NULL, OP_ACONST_NULL];
        emit_u16_op(&mut code_prim, OP_INVOKESTATIC, native_pass);
        code_prim.push(OP_POP);
        code_prim.push(OP_RETURN);

        let host_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/NativeHost",
            Some("java/lang/Object"),
            &[],
            &[MiniField {
                access_flags: ACC_PUBLIC,
                name: "f",
                descriptor: "I",
            }],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "<init>",
                    descriptor: "()V",
                    code: Some(init_code),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC | ACC_NATIVE,
                    name: "nativePass",
                    descriptor: "(ILjava/lang/Object;[Ljava/lang/String;)Ljava/lang/Object;",
                    code: None,
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_NATIVE,
                    name: "nativeInst",
                    descriptor: "(Ljava/lang/Object;)Ljava/lang/Object;",
                    code: None,
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "callerEscapesNew",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(code_esc_new),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "callerReturnsNative",
                    descriptor: "()Ljava/lang/Object;",
                    code: Some(code_ret_nat),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "callerParamEscape",
                    descriptor: "(Ljava/lang/Object;)V",
                    code: Some(code_param_esc),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC | ACC_STATIC,
                    name: "callerPrimOnly",
                    descriptor: "(I)V",
                    code: Some(code_prim),
                },
            ],
            cp_host,
        );

        // Virtual override: Base.work(Object) is pure Java; Sub extends Base overrides with native.
        let base_bytes = build_test_class(
            ACC_PUBLIC,
            "pkg/NatBase",
            Some("java/lang/Object"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "work",
                descriptor: "(Ljava/lang/Object;)V",
                code: Some(vec![OP_RETURN]),
            }],
            MiniCp::new(),
        );
        let sub_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/NatSub",
            Some("pkg/NatBase"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC | ACC_NATIVE,
                name: "work",
                descriptor: "(Ljava/lang/Object;)V",
                code: None,
            }],
            MiniCp::new(),
        );
        let mut cp_vcall = MiniCp::new();
        let base_cls = cp_vcall.class("pkg/NatBase");
        let base_init = cp_vcall.methodref("java/lang/Object", "<init>", "()V");
        let base_work = cp_vcall.methodref("pkg/NatBase", "work", "(Ljava/lang/Object;)V");
        let mut vcall_code = Vec::new();
        emit_u16_op(&mut vcall_code, OP_NEW, base_cls);
        vcall_code.push(OP_DUP);
        emit_u16_op(&mut vcall_code, OP_INVOKESPECIAL, base_init);
        vcall_code.push(OP_ASTORE_1);
        vcall_code.push(OP_ALOAD_0);
        vcall_code.push(OP_ALOAD_1);
        emit_u16_op(&mut vcall_code, OP_INVOKEVIRTUAL, base_work);
        vcall_code.push(OP_ALOAD_1);
        vcall_code.push(OP_ARETURN);
        let vcall_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/NatVCaller",
            Some("java/lang/Object"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC | ACC_STATIC,
                name: "callWork",
                descriptor: "(Lpkg/NatBase;)Ljava/lang/Object;",
                code: Some(vcall_code),
            }],
            cp_vcall,
        );

        let views = vec![
            parse_class(&host_bytes).unwrap(),
            parse_class(&base_bytes).unwrap(),
            parse_class(&sub_bytes).unwrap(),
            parse_class(&vcall_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [22u8; 32]).unwrap();

        let nat_pass_m = find_method(&summary, "pkg/NativeHost", "nativePass");
        assert_ne!(nat_pass_m.flags & FLAG_READS_SHARED, 0);
        assert_ne!(nat_pass_m.flags & FLAG_WRITES_SHARED, 0);
        assert_eq!(nat_pass_m.flags & FLAG_RETURNS_FRESH, 0);
        assert_eq!(nat_pass_m.flags & FLAG_ARG_ESCAPE_MASK, (0b110u16) << 6);

        let nat_inst_m = find_method(&summary, "pkg/NativeHost", "nativeInst");
        assert_eq!(nat_inst_m.flags & FLAG_ARG_ESCAPE_MASK, 0b1u16 << 6);
        assert_eq!(nat_inst_m.flags & FLAG_RETURNS_FRESH, 0);

        assert!(!summary
            .effectively_final_fields
            .iter()
            .any(|f| f.owner == "pkg/NativeHost" && f.name == "f"));
        assert_eq!(
            find_method(&summary, "pkg/NativeHost", "callerEscapesNew").flags & FLAG_RETURNS_FRESH,
            0
        );
        assert_eq!(
            find_method(&summary, "pkg/NativeHost", "callerReturnsNative").flags
                & FLAG_RETURNS_FRESH,
            0
        );
        assert_ne!(
            find_method(&summary, "pkg/NativeHost", "callerParamEscape").flags & 0x0040,
            0
        );
        assert_eq!(
            find_method(&summary, "pkg/NativeHost", "callerPrimOnly").flags & FLAG_ARG_ESCAPE_MASK,
            0
        );

        let base_work_m = find_method(&summary, "pkg/NatBase", "work");
        assert_ne!(base_work_m.flags & FLAG_READS_SHARED, 0);
        assert_ne!(base_work_m.flags & FLAG_WRITES_SHARED, 0);
        assert_ne!(base_work_m.flags & 0x0040, 0);
        assert_eq!(
            find_method(&summary, "pkg/NatVCaller", "callWork").flags & FLAG_RETURNS_FRESH,
            0
        );
    }

    #[test]
    fn cha03_object_methods_to_string_propagates_inherited_object_hash_code() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        fn add_record_to_string_and_hash_code(b: &mut ClassBuilder, rec_internal: &str) {
            let bsm_ref = b.add_methodref(
                "java/lang/runtime/ObjectMethods",
                "bootstrap",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/TypeDescriptor;Ljava/lang/Class;Ljava/lang/String;[Ljava/lang/invoke/MethodHandle;)Ljava/lang/Object;",
            );
            let bsm_mh = b.add_method_handle(6, bsm_ref);
            let bsm_idx = b.add_bootstrap_method(bsm_mh, Vec::new());

            let ts_indy = b.add_invoke_dynamic(
                bsm_idx,
                "toString",
                &format!("(L{rec_internal};)Ljava/lang/String;"),
            );
            let mut ts_code = vec![OP_ALOAD_0, OP_INVOKEDYNAMIC];
            ts_code.extend_from_slice(&ts_indy.to_be_bytes());
            ts_code.extend_from_slice(&[0, 0, OP_ARETURN]);
            b.add_method(ACC_PUBLIC | ACC_FINAL, "toString", "()Ljava/lang/String;", Some(ts_code));

            let hc_indy = b.add_invoke_dynamic(
                bsm_idx,
                "hashCode",
                &format!("(L{rec_internal};)I"),
            );
            let mut hc_code = vec![OP_ALOAD_0, OP_INVOKEDYNAMIC];
            hc_code.extend_from_slice(&hc_indy.to_be_bytes());
            hc_code.extend_from_slice(&[0, 0, 0xAC]);
            b.add_method(ACC_PUBLIC | ACC_FINAL, "hashCode", "()I", Some(hc_code));
        }

        // Leaf inherits Object.toString() (no toString override) and defines impure hashCode().
        let mut cp_leaf = MiniCp::new();
        let leaf_shared = cp_leaf.fieldref("pkg/HashImpureLeaf", "shared", "I");
        let mut hc_code = vec![OP_ICONST_M1];
        emit_u16_op(&mut hc_code, OP_PUTSTATIC, leaf_shared);
        hc_code.push(OP_ICONST_M1);
        hc_code.push(0xAC);
        let leaf_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/HashImpureLeaf",
            Some("java/lang/Object"),
            &[],
            &[MiniField {
                access_flags: ACC_PUBLIC | ACC_STATIC,
                name: "shared",
                descriptor: "I",
            }],
            &[MiniMethod {
                access_flags: ACC_PUBLIC,
                name: "hashCode",
                descriptor: "()I",
                code: Some(hc_code),
            }],
            cp_leaf,
        );

        let mut rec = ClassBuilder::new("pkg/HashImpureRecord");
        rec.access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("java/lang/Record"))
            .add_record_component("leaf", "Lpkg/HashImpureLeaf;", Vec::new());
        add_record_to_string_and_hash_code(&mut rec, "pkg/HashImpureRecord");
        let rec_bytes = rec.build();

        // Leaf overrides toString() purely AND overrides hashCode() impurely:
        // record toString() must stay pure since Object.toString() is NOT inherited.
        let mut cp_pure_ts = MiniCp::new();
        let pts_shared = cp_pure_ts.fieldref("pkg/PureToStringLeaf", "shared", "I");
        let mut pts_hc = vec![OP_ICONST_M1];
        emit_u16_op(&mut pts_hc, OP_PUTSTATIC, pts_shared);
        pts_hc.push(OP_ICONST_M1);
        pts_hc.push(0xAC);
        let pts_leaf_bytes = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/PureToStringLeaf",
            Some("java/lang/Object"),
            &[],
            &[MiniField {
                access_flags: ACC_PUBLIC | ACC_STATIC,
                name: "shared",
                descriptor: "I",
            }],
            &[
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "toString",
                    descriptor: "()Ljava/lang/String;",
                    code: Some(vec![OP_ACONST_NULL, OP_ARETURN]),
                },
                MiniMethod {
                    access_flags: ACC_PUBLIC,
                    name: "hashCode",
                    descriptor: "()I",
                    code: Some(pts_hc),
                },
            ],
            cp_pure_ts,
        );

        let mut pts_rec = ClassBuilder::new("pkg/PureToStringRecord");
        pts_rec
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("java/lang/Record"))
            .add_record_component("leaf", "Lpkg/PureToStringLeaf;", Vec::new());
        add_record_to_string_and_hash_code(&mut pts_rec, "pkg/PureToStringRecord");
        let pts_rec_bytes = pts_rec.build();

        let views = vec![
            parse_class(&leaf_bytes).unwrap(),
            parse_class(&rec_bytes).unwrap(),
            parse_class(&pts_leaf_bytes).unwrap(),
            parse_class(&pts_rec_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [23u8; 32]).unwrap();

        let rec_ts = find_method(&summary, "pkg/HashImpureRecord", "toString");
        assert_ne!(
            rec_ts.flags & FLAG_WRITES_SHARED,
            0,
            "record toString() must propagate component hashCode() effects when component inherits Object.toString()"
        );
        assert_ne!(
            find_method(&summary, "pkg/HashImpureRecord", "hashCode").flags & FLAG_WRITES_SHARED,
            0
        );

        assert!(is_pure_method_flags(
            find_method(&summary, "pkg/PureToStringRecord", "toString").flags
        ));
        assert_ne!(
            find_method(&summary, "pkg/PureToStringRecord", "hashCode").flags & FLAG_WRITES_SHARED,
            0
        );
    }

    #[test]
    fn cha01_objects_callbacks_model_virtual_effects_escapes_and_preserve_pure_helpers() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        // 1. PureLeaf (final, pure hashCode / equals / toString).
        let mut pure_leaf = ClassBuilder::new("pkg/PureObjLeaf");
        pure_leaf.access_flags(ACC_PUBLIC | ACC_FINAL);
        pure_leaf.add_method(
            ACC_PUBLIC,
            "hashCode",
            "()I",
            Some(vec![OP_ICONST_M1, OP_IRETURN]),
        );
        pure_leaf.add_method(
            ACC_PUBLIC,
            "equals",
            "(Ljava/lang/Object;)Z",
            Some(vec![OP_ICONST_M1, OP_IRETURN]),
        );
        pure_leaf.add_method(
            ACC_PUBLIC,
            "toString",
            "()Ljava/lang/String;",
            Some(vec![OP_ACONST_NULL, OP_ARETURN]),
        );
        let pure_leaf_bytes = pure_leaf.build();

        // 2. ImpureObj:
        //    - <init>() writes `this.f` and calls `Objects.hashCode(this)` -> `this` escapes in
        //      hashCode(), so `f` must NOT be effectively final!
        //    - hashCode() writes `shared` AND escapes `this`.
        //    - equals(Object other) writes `shared` AND leaks `other` (arg 0).
        //    - toString() sets `FLAG_HAS_ENV_OR_CLOCK` (calls System.nanoTime).
        let mut imp = ClassBuilder::new("pkg/ImpureObj");
        imp.access_flags(ACC_PUBLIC | ACC_FINAL);
        imp.add_field(ACC_PUBLIC | ACC_STATIC, "shared", "I");
        imp.add_field(ACC_PUBLIC | ACC_STATIC, "leaked", "Ljava/lang/Object;");
        imp.add_field(ACC_PUBLIC, "f", "I");

        let obj_init = imp.add_methodref("java/lang/Object", "<init>", "()V");
        let f_ref = imp.add_fieldref("pkg/ImpureObj", "f", "I");
        let shared_ref = imp.add_fieldref("pkg/ImpureObj", "shared", "I");
        let leaked_ref = imp.add_fieldref("pkg/ImpureObj", "leaked", "Ljava/lang/Object;");
        let obj_hashcode = imp.add_methodref("java/util/Objects", "hashCode", "(Ljava/lang/Object;)I");
        let nano_time = imp.add_methodref("java/lang/System", "nanoTime", "()J");

        let mut imp_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut imp_init, OP_INVOKESPECIAL, obj_init);
        imp_init.push(OP_ALOAD_0);
        imp_init.push(OP_ICONST_M1);
        emit_u16_op(&mut imp_init, OP_PUTFIELD, f_ref);
        imp_init.push(OP_ALOAD_0);
        emit_u16_op(&mut imp_init, OP_INVOKESTATIC, obj_hashcode);
        imp_init.push(OP_POP);
        imp_init.push(OP_RETURN);
        imp.add_method(ACC_PUBLIC, "<init>", "()V", Some(imp_init));

        let mut imp_hc = vec![OP_ICONST_M1];
        emit_u16_op(&mut imp_hc, OP_PUTSTATIC, shared_ref);
        imp_hc.push(OP_ALOAD_0);
        emit_u16_op(&mut imp_hc, OP_PUTSTATIC, leaked_ref);
        imp_hc.push(OP_ICONST_M1);
        imp_hc.push(OP_IRETURN);
        imp.add_method(ACC_PUBLIC, "hashCode", "()I", Some(imp_hc));

        let mut imp_eq = vec![OP_ICONST_M1];
        emit_u16_op(&mut imp_eq, OP_PUTSTATIC, shared_ref);
        imp_eq.push(OP_ALOAD_0);
        emit_u16_op(&mut imp_eq, OP_PUTSTATIC, leaked_ref);
        imp_eq.push(OP_ALOAD_1);
        emit_u16_op(&mut imp_eq, OP_PUTSTATIC, leaked_ref);
        imp_eq.push(OP_ICONST_M1);
        imp_eq.push(OP_IRETURN);
        imp.add_method(ACC_PUBLIC, "equals", "(Ljava/lang/Object;)Z", Some(imp_eq));

        let mut imp_ts = Vec::new();
        emit_u16_op(&mut imp_ts, OP_INVOKESTATIC, nano_time);
        imp_ts.push(OP_POP2);
        imp_ts.push(OP_ACONST_NULL);
        imp_ts.push(OP_ARETURN);
        imp.add_method(ACC_PUBLIC, "toString", "()Ljava/lang/String;", Some(imp_ts));
        let imp_bytes = imp.build();

        // 3. Caller exercising pure Objects helpers, pure callbacks, impure callbacks, varargs hash,
        //    and incomplete/open-world Object callbacks.
        let mut caller = ClassBuilder::new("pkg/ObjectsCaller");
        caller.access_flags(ACC_PUBLIC | ACC_FINAL);
        let m_is_null = caller.add_methodref("java/util/Objects", "isNull", "(Ljava/lang/Object;)Z");
        let m_non_null = caller.add_methodref("java/util/Objects", "nonNull", "(Ljava/lang/Object;)Z");
        let m_req = caller.add_methodref(
            "java/util/Objects",
            "requireNonNull",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
        );
        let m_req_sup = caller.add_methodref(
            "java/util/Objects",
            "requireNonNull",
            "(Ljava/lang/Object;Ljava/util/function/Supplier;)Ljava/lang/Object;",
        );
        let m_check_idx = caller.add_methodref("java/util/Objects", "checkIndex", "(II)I");
        let m_hc = caller.add_methodref("java/util/Objects", "hashCode", "(Ljava/lang/Object;)I");
        let m_hash = caller.add_methodref("java/util/Objects", "hash", "([Ljava/lang/Object;)I");
        let m_eq = caller.add_methodref(
            "java/util/Objects",
            "equals",
            "(Ljava/lang/Object;Ljava/lang/Object;)Z",
        );
        let m_deq = caller.add_methodref(
            "java/util/Objects",
            "deepEquals",
            "(Ljava/lang/Object;Ljava/lang/Object;)Z",
        );
        let m_ts = caller.add_methodref(
            "java/util/Objects",
            "toString",
            "(Ljava/lang/Object;)Ljava/lang/String;",
        );
        let m_ts_def = caller.add_methodref(
            "java/util/Objects",
            "toString",
            "(Ljava/lang/Object;Ljava/lang/String;)Ljava/lang/String;",
        );
        let obj_cls = caller.add_class("java/lang/Object");

        // pureHelpers(Object o, int idx): isNull, nonNull, requireNonNull, checkIndex -> MUST stay pure & non-escaping.
        let mut code_pure_helpers = vec![OP_ALOAD_0];
        emit_u16_op(&mut code_pure_helpers, OP_INVOKESTATIC, m_is_null);
        code_pure_helpers.push(OP_POP);
        code_pure_helpers.push(OP_ALOAD_0);
        emit_u16_op(&mut code_pure_helpers, OP_INVOKESTATIC, m_non_null);
        code_pure_helpers.push(OP_POP);
        code_pure_helpers.push(OP_ALOAD_0);
        emit_u16_op(&mut code_pure_helpers, OP_INVOKESTATIC, m_req);
        code_pure_helpers.push(OP_POP);
        code_pure_helpers.push(OP_ILOAD_1);
        code_pure_helpers.push(OP_ICONST_5);
        emit_u16_op(&mut code_pure_helpers, OP_INVOKESTATIC, m_check_idx);
        code_pure_helpers.push(OP_IRETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "pureHelpers",
            "(Ljava/lang/Object;I)I",
            Some(code_pure_helpers),
        );

        // reqSupplier(Object o, Supplier s): Objects.requireNonNull(o, s) -> NOT pure, args escape.
        let mut code_req_sup = vec![OP_ALOAD_0, OP_ALOAD_1];
        emit_u16_op(&mut code_req_sup, OP_INVOKESTATIC, m_req_sup);
        code_req_sup.push(OP_POP);
        code_req_sup.push(OP_RETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "reqSupplier",
            "(Ljava/lang/Object;Ljava/util/function/Supplier;)V",
            Some(code_req_sup),
        );

        // pureCallbacks(PureObjLeaf a, PureObjLeaf b, String def):
        // hashCode(a), hash(a), equals(a, b), deepEquals(a, b), toString(a), toString(a, def) -> pure & non-escaping.
        let mut code_pure_cb = vec![OP_ALOAD_0];
        emit_u16_op(&mut code_pure_cb, OP_INVOKESTATIC, m_hc);
        code_pure_cb.push(OP_POP);
        code_pure_cb.push(OP_ICONST_1);
        emit_u16_op(&mut code_pure_cb, OP_ANEWARRAY, obj_cls);
        code_pure_cb.push(OP_DUP);
        code_pure_cb.push(OP_ICONST_0);
        code_pure_cb.push(OP_ALOAD_0);
        code_pure_cb.push(OP_AASTORE);
        emit_u16_op(&mut code_pure_cb, OP_INVOKESTATIC, m_hash);
        code_pure_cb.push(OP_POP);
        code_pure_cb.push(OP_ALOAD_0);
        code_pure_cb.push(OP_ALOAD_1);
        emit_u16_op(&mut code_pure_cb, OP_INVOKESTATIC, m_eq);
        code_pure_cb.push(OP_POP);
        code_pure_cb.push(OP_ALOAD_0);
        code_pure_cb.push(OP_ALOAD_1);
        emit_u16_op(&mut code_pure_cb, OP_INVOKESTATIC, m_deq);
        code_pure_cb.push(OP_POP);
        code_pure_cb.push(OP_ALOAD_0);
        emit_u16_op(&mut code_pure_cb, OP_INVOKESTATIC, m_ts);
        code_pure_cb.push(OP_POP);
        code_pure_cb.push(OP_ALOAD_0);
        code_pure_cb.push(OP_ALOAD_2);
        emit_u16_op(&mut code_pure_cb, OP_INVOKESTATIC, m_ts_def);
        code_pure_cb.push(OP_POP);
        code_pure_cb.push(OP_RETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "pureCallbacks",
            "(Lpkg/PureObjLeaf;Lpkg/PureObjLeaf;Ljava/lang/String;)V",
            Some(code_pure_cb),
        );

        // impureEquals(ImpureObj a, Object b): Objects.equals(a, b) -> WRITES_SHARED and escapes both a (arg0) & b (arg1)!
        let mut code_imp_eq = vec![OP_ALOAD_0, OP_ALOAD_1];
        emit_u16_op(&mut code_imp_eq, OP_INVOKESTATIC, m_eq);
        code_imp_eq.push(OP_IRETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "impureEquals",
            "(Lpkg/ImpureObj;Ljava/lang/Object;)Z",
            Some(code_imp_eq),
        );

        // impureToString(ImpureObj a): Objects.toString(a) -> inherits FLAG_HAS_ENV_OR_CLOCK!
        let mut code_imp_ts = vec![OP_ALOAD_0];
        emit_u16_op(&mut code_imp_ts, OP_INVOKESTATIC, m_ts);
        code_imp_ts.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "impureToString",
            "(Lpkg/ImpureObj;)Ljava/lang/String;",
            Some(code_imp_ts),
        );

        // impureHashVarargs(ImpureObj a): Objects.hash(a) -> WRITES_SHARED and escapes a!
        let mut code_imp_hash = vec![OP_ICONST_1];
        emit_u16_op(&mut code_imp_hash, OP_ANEWARRAY, obj_cls);
        code_imp_hash.push(OP_DUP);
        code_imp_hash.push(OP_ICONST_0);
        code_imp_hash.push(OP_ALOAD_0);
        code_imp_hash.push(OP_AASTORE);
        emit_u16_op(&mut code_imp_hash, OP_INVOKESTATIC, m_hash);
        code_imp_hash.push(OP_IRETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "impureHashVarargs",
            "(Lpkg/ImpureObj;)I",
            Some(code_imp_hash),
        );

        // openObjectDeepEquals(Object a, Object b): Objects.deepEquals(a, b) -> conservative effects & escapes.
        let mut code_open_deq = vec![OP_ALOAD_0, OP_ALOAD_1];
        emit_u16_op(&mut code_open_deq, OP_INVOKESTATIC, m_deq);
        code_open_deq.push(OP_IRETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "openObjectDeepEquals",
            "(Ljava/lang/Object;Ljava/lang/Object;)Z",
            Some(code_open_deq),
        );

        // openHashVarargs(Object o): Objects.hash(o) -> incomplete resolution -> conservative effects & escapes.
        let mut code_open_hash = vec![OP_ICONST_1];
        emit_u16_op(&mut code_open_hash, OP_ANEWARRAY, obj_cls);
        code_open_hash.push(OP_DUP);
        code_open_hash.push(OP_ICONST_0);
        code_open_hash.push(OP_ALOAD_0);
        code_open_hash.push(OP_AASTORE);
        emit_u16_op(&mut code_open_hash, OP_INVOKESTATIC, m_hash);
        code_open_hash.push(OP_IRETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "openHashVarargs",
            "(Ljava/lang/Object;)I",
            Some(code_open_hash),
        );

        let caller_bytes = caller.build();
        let views = vec![
            parse_class(&pure_leaf_bytes).unwrap(),
            parse_class(&imp_bytes).unwrap(),
            parse_class(&caller_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [31u8; 32]).unwrap();

        // ImpureObj.<init> escaped `this` via Objects.hashCode(this) -> field `f` must NOT be EF.
        assert!(
            !summary
                .effectively_final_fields
                .iter()
                .any(|f| f.owner == "pkg/ImpureObj" && f.name == "f"),
            "Objects.hashCode(this) in <init> calling escaping hashCode() must prevent EF"
        );

        let pure_helpers = find_method(&summary, "pkg/ObjectsCaller", "pureHelpers");
        assert!(is_pure_method_flags(pure_helpers.flags), "{:?}", pure_helpers);
        assert_eq!(pure_helpers.flags & FLAG_ARG_ESCAPE_MASK, 0);

        let req_sup = find_method(&summary, "pkg/ObjectsCaller", "reqSupplier");
        assert!(!is_pure_method_flags(req_sup.flags));
        assert_ne!(req_sup.flags & FLAG_WRITES_SHARED, 0);
        assert_eq!(req_sup.flags & FLAG_ARG_ESCAPE_MASK, 0b11u16 << 6);

        let pure_cb = find_method(&summary, "pkg/ObjectsCaller", "pureCallbacks");
        assert!(is_pure_method_flags(pure_cb.flags), "{:?}", pure_cb);
        assert_eq!(pure_cb.flags & FLAG_ARG_ESCAPE_MASK, 0);

        let imp_eq_m = find_method(&summary, "pkg/ObjectsCaller", "impureEquals");
        assert_ne!(imp_eq_m.flags & FLAG_WRITES_SHARED, 0);
        assert_eq!(imp_eq_m.flags & FLAG_ARG_ESCAPE_MASK, 0b11u16 << 6);

        let imp_ts_m = find_method(&summary, "pkg/ObjectsCaller", "impureToString");
        assert_ne!(imp_ts_m.flags & FLAG_HAS_ENV_OR_CLOCK, 0);

        let imp_hash_m = find_method(&summary, "pkg/ObjectsCaller", "impureHashVarargs");
        assert_ne!(imp_hash_m.flags & FLAG_WRITES_SHARED, 0);
        assert_ne!(imp_hash_m.flags & (1u16 << 6), 0);

        let open_deq_m = find_method(&summary, "pkg/ObjectsCaller", "openObjectDeepEquals");
        assert_ne!(open_deq_m.flags & FLAG_READS_SHARED, 0);
        assert_ne!(open_deq_m.flags & FLAG_WRITES_SHARED, 0);
        assert_eq!(open_deq_m.flags & FLAG_ARG_ESCAPE_MASK, 0b11u16 << 6);

        let open_hash_m = find_method(&summary, "pkg/ObjectsCaller", "openHashVarargs");
        assert_ne!(open_hash_m.flags & FLAG_READS_SHARED, 0);
        assert_ne!(open_hash_m.flags & FLAG_WRITES_SHARED, 0);
        assert_ne!(open_hash_m.flags & (1u16 << 6), 0);
    }

    #[test]
    fn cha02_must_sync_requires_all_normal_paths_and_all_dispatch_targets() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        // 1. Interface `pkg/SyncIface` with two implementations:
        //    - `SyncImpl.step()` is ACC_SYNCHRONIZED (must-sync).
        //    - `NoSyncImpl.step()` is empty (no sync).
        let mut iface = ClassBuilder::new("pkg/SyncIface");
        iface.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        iface.add_method(ACC_PUBLIC | ACC_ABSTRACT, "step", "()V", None);
        let iface_bytes = iface.build();

        let mut sync_impl = ClassBuilder::new("pkg/SyncImpl");
        sync_impl
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .add_interface("pkg/SyncIface");
        sync_impl.add_method(
            ACC_PUBLIC | ACC_SYNCHRONIZED,
            "step",
            "()V",
            Some(vec![OP_RETURN]),
        );
        let sync_impl_bytes = sync_impl.build();

        let mut no_sync_impl = ClassBuilder::new("pkg/NoSyncImpl");
        no_sync_impl
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .add_interface("pkg/SyncIface");
        no_sync_impl.add_method(ACC_PUBLIC, "step", "()V", Some(vec![OP_RETURN]));
        let no_sync_impl_bytes = no_sync_impl.build();

        // 2. Interface `pkg/AllSyncIface` where ALL implementations must-sync on all normal paths:
        //    - `AllSyncA.step()` is ACC_SYNCHRONIZED.
        //    - `AllSyncB.step(boolean)` syncs in BOTH branches of an if/else before returning.
        let mut all_iface = ClassBuilder::new("pkg/AllSyncIface");
        all_iface.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        all_iface.add_method(ACC_PUBLIC | ACC_ABSTRACT, "step", "()V", None);
        let all_iface_bytes = all_iface.build();

        let mut all_a = ClassBuilder::new("pkg/AllSyncA");
        all_a
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .add_interface("pkg/AllSyncIface");
        all_a.add_method(
            ACC_PUBLIC | ACC_SYNCHRONIZED,
            "step",
            "()V",
            Some(vec![OP_RETURN]),
        );
        let all_a_bytes = all_a.build();

        let mut all_b = ClassBuilder::new("pkg/AllSyncB");
        all_b
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .add_interface("pkg/AllSyncIface");
        let b_lock_ref = all_b.add_interface_methodref("java/util/concurrent/locks/Lock", "lock", "()V");
        // if (iconst_0 == 0) lock() else lock(); return
        let mut all_b_code = vec![OP_ICONST_0];
        emit_branch_i16(&mut all_b_code, OP_IFEQ, 12); // -> bci 13
        all_b_code.push(OP_ACONST_NULL);
        emit_u16_op(&mut all_b_code, OP_INVOKEINTERFACE, b_lock_ref);
        all_b_code.push(1);
        all_b_code.push(0);
        emit_branch_i16(&mut all_b_code, OP_GOTO, 9); // -> bci 19 (return)
        // bci 13:
        all_b_code.push(OP_ACONST_NULL);
        emit_u16_op(&mut all_b_code, OP_INVOKEINTERFACE, b_lock_ref);
        all_b_code.push(1);
        all_b_code.push(0);
        // bci 19:
        all_b_code.push(OP_RETURN);
        all_b.add_method(ACC_PUBLIC, "step", "()V", Some(all_b_code));
        let all_b_bytes = all_b.build();

        // 3. Caller `pkg/MustSyncCaller`:
        //    - `maybeSync(boolean)`: has sync ONLY on one branch (`FLAG_HAS_SYNC != 0`, NOT `FLAG_MUST_SYNC`).
        //    - `loopCallingMaybeSync()`: loops calling `maybeSync(false)` -> MUST have `FLAG_HAS_YIELD_FREE_LOOP`!
        //    - `loopCallingMixedDispatch(SyncIface)`: loops calling `SyncIface.step()` -> MUST have `FLAG_HAS_YIELD_FREE_LOOP`!
        //    - `loopCallingAllSyncDispatch(AllSyncIface)`: loops calling `AllSyncIface.step()` -> MUST NOT have `FLAG_HAS_YIELD_FREE_LOOP`!
        let mut caller = ClassBuilder::new("pkg/MustSyncCaller");
        caller.access_flags(ACC_PUBLIC | ACC_FINAL);
        let c_lock = caller.add_interface_methodref("java/util/concurrent/locks/Lock", "lock", "()V");
        let c_maybe = caller.add_methodref("pkg/MustSyncCaller", "maybeSync", "(Z)V");
        let c_mixed_step = caller.add_interface_methodref("pkg/SyncIface", "step", "()V");
        let c_all_step = caller.add_interface_methodref("pkg/AllSyncIface", "step", "()V");

        // maybeSync(boolean b): if (!b) return; lock.lock(); return;
        let mut maybe_code = vec![0x1A]; // iload_0
        emit_branch_i16(&mut maybe_code, OP_IFEQ, 9); // -> bci 10 (return)
        maybe_code.push(OP_ACONST_NULL);
        emit_u16_op(&mut maybe_code, OP_INVOKEINTERFACE, c_lock);
        maybe_code.push(1);
        maybe_code.push(0);
        maybe_code.push(OP_RETURN);
        caller.add_method(ACC_PUBLIC | ACC_STATIC, "maybeSync", "(Z)V", Some(maybe_code));

        // loopCallingMaybeSync(): loop: maybeSync(false); goto loop
        let mut loop_maybe = vec![OP_ICONST_0];
        emit_u16_op(&mut loop_maybe, OP_INVOKESTATIC, c_maybe);
        emit_branch_i16(&mut loop_maybe, OP_GOTO, -4);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopCallingMaybeSync",
            "()V",
            Some(loop_maybe),
        );

        // loopCallingMixedDispatch(SyncIface s): loop: s.step(); goto loop
        let mut loop_mixed = vec![OP_ALOAD_0];
        emit_u16_op(&mut loop_mixed, OP_INVOKEINTERFACE, c_mixed_step);
        loop_mixed.push(1);
        loop_mixed.push(0);
        emit_branch_i16(&mut loop_mixed, OP_GOTO, -6);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopCallingMixedDispatch",
            "(Lpkg/SyncIface;)V",
            Some(loop_mixed),
        );

        // loopCallingAllSyncDispatch(AllSyncIface s): loop: s.step(); goto loop
        let mut loop_all = vec![OP_ALOAD_0];
        emit_u16_op(&mut loop_all, OP_INVOKEINTERFACE, c_all_step);
        loop_all.push(1);
        loop_all.push(0);
        emit_branch_i16(&mut loop_all, OP_GOTO, -6);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopCallingAllSyncDispatch",
            "(Lpkg/AllSyncIface;)V",
            Some(loop_all),
        );

        let caller_bytes = caller.build();
        let views = vec![
            parse_class(&iface_bytes).unwrap(),
            parse_class(&sync_impl_bytes).unwrap(),
            parse_class(&no_sync_impl_bytes).unwrap(),
            parse_class(&all_iface_bytes).unwrap(),
            parse_class(&all_a_bytes).unwrap(),
            parse_class(&all_b_bytes).unwrap(),
            parse_class(&caller_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [32u8; 32]).unwrap();

        let maybe_m = find_method(&summary, "pkg/MustSyncCaller", "maybeSync");
        assert_ne!(maybe_m.flags & FLAG_HAS_SYNC, 0);
        assert_eq!(maybe_m.flags & FLAG_RESERVED, 0, "FLAG_MUST_SYNC must not leak into MethodSummaryEntry");

        let loop_maybe_m = find_method(&summary, "pkg/MustSyncCaller", "loopCallingMaybeSync");
        assert_ne!(
            loop_maybe_m.flags & FLAG_HAS_YIELD_FREE_LOOP,
            0,
            "conditional sync helper must NOT eliminate loop in caller"
        );

        let loop_mixed_m = find_method(&summary, "pkg/MustSyncCaller", "loopCallingMixedDispatch");
        assert_ne!(
            loop_mixed_m.flags & FLAG_HAS_YIELD_FREE_LOOP,
            0,
            "mixed sync/non-sync CHA dispatch must NOT eliminate loop in caller"
        );

        let loop_all_m = find_method(&summary, "pkg/MustSyncCaller", "loopCallingAllSyncDispatch");
        assert_eq!(
            loop_all_m.flags & FLAG_HAS_YIELD_FREE_LOOP,
            0,
            "loop calling interface where ALL dispatch targets must-sync along all normal paths should be eliminated"
        );
    }

    #[test]
    fn i_stat_01_fresh_array_aaload_propagates_escape_and_bumps_cache_version() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        assert!(
            SUMMARY_VERSION >= 2,
            "SUMMARY_VERSION must be bumped to invalidate v1 persisted summaries"
        );

        // 1. BoxEscape.<init>: writes `this.x = -1`, then `Object[] box = { this }; SINK = box[0];`
        //    `this` escapes through `AALOAD` on a fresh local array, so `BoxEscape.x` is NOT EF.
        let mut box_cls = ClassBuilder::new("pkg/BoxEscape");
        box_cls.access_flags(ACC_PUBLIC | ACC_FINAL);
        box_cls.add_field(ACC_PUBLIC, "x", "I");
        box_cls.add_field(ACC_PUBLIC | ACC_STATIC, "SINK", "Ljava/lang/Object;");
        let obj_init = box_cls.add_methodref("java/lang/Object", "<init>", "()V");
        let x_ref = box_cls.add_fieldref("pkg/BoxEscape", "x", "I");
        let sink_ref = box_cls.add_fieldref("pkg/BoxEscape", "SINK", "Ljava/lang/Object;");
        let obj_cls = box_cls.add_class("java/lang/Object");

        let mut init_code = vec![OP_ALOAD_0];
        emit_u16_op(&mut init_code, OP_INVOKESPECIAL, obj_init);
        init_code.push(OP_ALOAD_0);
        init_code.push(OP_ICONST_M1);
        emit_u16_op(&mut init_code, OP_PUTFIELD, x_ref);
        init_code.push(OP_ICONST_1);
        emit_u16_op(&mut init_code, OP_ANEWARRAY, obj_cls);
        init_code.push(OP_DUP);
        init_code.push(OP_ICONST_0);
        init_code.push(OP_ALOAD_0);
        init_code.push(OP_AASTORE);
        init_code.push(OP_ICONST_0);
        init_code.push(OP_AALOAD);
        emit_u16_op(&mut init_code, OP_PUTSTATIC, sink_ref);
        init_code.push(OP_RETURN);
        box_cls.add_method(ACC_PUBLIC, "<init>", "()V", Some(init_code));

        // 2. Nested array: `Object[][] outer = new Object[1][]; Object[] inner = { this }; outer[0] = inner; SINK = outer[0][0];`
        let mut nested_cls = ClassBuilder::new("pkg/NestedBoxEscape");
        nested_cls.access_flags(ACC_PUBLIC | ACC_FINAL);
        nested_cls.add_field(ACC_PUBLIC, "y", "I");
        let n_obj_init = nested_cls.add_methodref("java/lang/Object", "<init>", "()V");
        let n_y_ref = nested_cls.add_fieldref("pkg/NestedBoxEscape", "y", "I");
        let n_sink_ref =
            nested_cls.add_fieldref("pkg/BoxEscape", "SINK", "Ljava/lang/Object;");
        let n_obj_cls = nested_cls.add_class("java/lang/Object");
        let n_obj_arr_cls = nested_cls.add_class("[Ljava/lang/Object;");

        let mut nested_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut nested_init, OP_INVOKESPECIAL, n_obj_init);
        nested_init.push(OP_ALOAD_0);
        nested_init.push(OP_ICONST_M1);
        emit_u16_op(&mut nested_init, OP_PUTFIELD, n_y_ref);
        nested_init.push(OP_ICONST_1);
        emit_u16_op(&mut nested_init, OP_ANEWARRAY, n_obj_arr_cls);
        nested_init.push(0x4C); // astore_1 (outer)
        nested_init.push(OP_ICONST_1);
        emit_u16_op(&mut nested_init, OP_ANEWARRAY, n_obj_cls);
        nested_init.push(OP_DUP);
        nested_init.push(OP_ICONST_0);
        nested_init.push(OP_ALOAD_0);
        nested_init.push(OP_AASTORE);
        nested_init.push(0x4D); // astore_2 (inner)
        nested_init.push(OP_ALOAD_1);
        nested_init.push(OP_ICONST_0);
        nested_init.push(OP_ALOAD_2);
        nested_init.push(OP_AASTORE);
        nested_init.push(OP_ALOAD_1);
        nested_init.push(OP_ICONST_0);
        nested_init.push(OP_AALOAD);
        nested_init.push(OP_ICONST_0);
        nested_init.push(OP_AALOAD);
        emit_u16_op(&mut nested_init, OP_PUTSTATIC, n_sink_ref);
        nested_init.push(OP_RETURN);
        nested_cls.add_method(ACC_PUBLIC, "<init>", "()V", Some(nested_init));

        // 3. Static helpers:
        //    - returnFromBox(Object p): Object[] b = { p }; return b[0]; -> arg0 returns, not fresh
        //    - leakViaReturn(Object p): SINK = returnFromBox(p); -> arg0 escapes
        //    - loopBackEdgeStore(Object p): b = new Object[1]; loop: SINK = b[0]; b[0] = p; ifeq loop; return
        //      (AALOAD executed before AASTORE in back-edge!) -> arg0 must escape!
        //    - localBoxOnly(): Object[] b = { "ok" }; return b[0]; -> confined fresh array read stays free of FLAG_READS_SHARED & FLAG_WRITES_SHARED!
        let mut helpers = ClassBuilder::new("pkg/BoxHelpers");
        helpers.access_flags(ACC_PUBLIC | ACC_FINAL);
        let h_obj_cls = helpers.add_class("java/lang/Object");
        let h_sink_ref = helpers.add_fieldref("pkg/BoxEscape", "SINK", "Ljava/lang/Object;");
        let h_ret_from_box = helpers.add_methodref(
            "pkg/BoxHelpers",
            "returnFromBox",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
        );
        let h_str_cls = helpers.add_class("java/lang/String");

        let mut ret_box_code = vec![OP_ICONST_1];
        emit_u16_op(&mut ret_box_code, OP_ANEWARRAY, h_obj_cls);
        ret_box_code.push(OP_DUP);
        ret_box_code.push(OP_ICONST_0);
        ret_box_code.push(OP_ALOAD_0);
        ret_box_code.push(OP_AASTORE);
        ret_box_code.push(OP_ICONST_0);
        ret_box_code.push(OP_AALOAD);
        ret_box_code.push(OP_ARETURN);
        helpers.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "returnFromBox",
            "(Ljava/lang/Object;)Ljava/lang/Object;",
            Some(ret_box_code),
        );

        let mut leak_ret_code = vec![OP_ALOAD_0];
        emit_u16_op(&mut leak_ret_code, OP_INVOKESTATIC, h_ret_from_box);
        emit_u16_op(&mut leak_ret_code, OP_PUTSTATIC, h_sink_ref);
        leak_ret_code.push(OP_RETURN);
        helpers.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "leakViaReturn",
            "(Ljava/lang/Object;)V",
            Some(leak_ret_code),
        );

        // loopBackEdgeStore(Object p, int c):
        // bci 0: iconst_1; 1: anewarray; 4: astore_2
        // loop (bci 5): aload_2; iconst_0; aaload; putstatic SINK;
        // aload_2; iconst_0; aload_0; aastore; iload_1; ifeq -> loop (bci 5 - current_bci)
        // return
        let mut back_edge_code = vec![OP_ICONST_1];
        emit_u16_op(&mut back_edge_code, OP_ANEWARRAY, h_obj_cls);
        back_edge_code.push(0x4D); // astore_2
        let loop_bci = back_edge_code.len() as i16;
        back_edge_code.push(OP_ALOAD_2);
        back_edge_code.push(OP_ICONST_0);
        back_edge_code.push(OP_AALOAD);
        emit_u16_op(&mut back_edge_code, OP_PUTSTATIC, h_sink_ref);
        back_edge_code.push(OP_ALOAD_2);
        back_edge_code.push(OP_ICONST_0);
        back_edge_code.push(OP_ALOAD_0);
        back_edge_code.push(OP_AASTORE);
        back_edge_code.push(OP_ILOAD_1);
        let branch_bci = back_edge_code.len() as i16;
        emit_branch_i16(&mut back_edge_code, OP_IFEQ, loop_bci - branch_bci);
        back_edge_code.push(OP_RETURN);
        helpers.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopBackEdgeStore",
            "(Ljava/lang/Object;I)V",
            Some(back_edge_code),
        );

        // localBoxOnly(): new Object[1] -> box[0] = "ok" (via LDC? use String[1] with null/fresh or param-free) -> no shared reads/writes.
        // Build `String[] s = new String[1]; return s[0];`
        let mut local_only_code = vec![OP_ICONST_1];
        emit_u16_op(&mut local_only_code, OP_ANEWARRAY, h_str_cls);
        local_only_code.push(OP_ICONST_0);
        local_only_code.push(OP_AALOAD);
        local_only_code.push(OP_ARETURN);
        helpers.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "localBoxOnly",
            "()Ljava/lang/Object;",
            Some(local_only_code),
        );

        let box_bytes = box_cls.build();
        let nested_bytes = nested_cls.build();
        let helpers_bytes = helpers.build();
        let views = vec![
            parse_class(&box_bytes).unwrap(),
            parse_class(&nested_bytes).unwrap(),
            parse_class(&helpers_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [41u8; 32]).unwrap();

        assert!(
            !summary
                .effectively_final_fields
                .iter()
                .any(|f| f.owner == "pkg/BoxEscape" && f.name == "x"),
            "`this` loaded through AALOAD into PUTSTATIC must invalidate EF"
        );
        assert!(
            !summary
                .effectively_final_fields
                .iter()
                .any(|f| f.owner == "pkg/NestedBoxEscape" && f.name == "y"),
            "`this` loaded through nested Object[][] AALOAD into PUTSTATIC must invalidate EF"
        );

        let ret_m = find_method(&summary, "pkg/BoxHelpers", "returnFromBox");
        assert_eq!(ret_m.flags & FLAG_RETURNS_FRESH, 0);

        let leak_ret_m = find_method(&summary, "pkg/BoxHelpers", "leakViaReturn");
        assert_ne!(
            leak_ret_m.flags & (1u16 << 6),
            0,
            "param stored in box and returned via AALOAD must escape caller arg 0"
        );

        let back_m = find_method(&summary, "pkg/BoxHelpers", "loopBackEdgeStore");
        assert_ne!(
            back_m.flags & (1u16 << 6),
            0,
            "loop back-edge AASTORE -> AALOAD must propagate param escape"
        );

        let local_m = find_method(&summary, "pkg/BoxHelpers", "localBoxOnly");
        assert_eq!(local_m.flags & (FLAG_READS_SHARED | FLAG_WRITES_SHARED), 0);
        assert_eq!(local_m.flags & FLAG_RETURNS_FRESH, 0);
    }

    #[test]
    fn i_stat_02_must_sync_does_not_seal_exceptional_exits() {
        use crate::classfile::parser::test_builder::ClassBuilder;
        use crate::classfile::parser::ExceptionHandler;

        let mut cls = ClassBuilder::new("pkg/ExcSyncCases");
        cls.access_flags(ACC_PUBLIC | ACC_FINAL);
        let m_lock = cls.add_interface_methodref("java/util/concurrent/locks/Lock", "lock", "()V");
        let ex_cls = cls.add_class("java/lang/RuntimeException");
        let ex_init = cls.add_methodref("java/lang/RuntimeException", "<init>", "()V");
        let m_may_throw = cls.add_methodref("pkg/ExcSyncCases", "mayThrowBeforeSync", "(Z)V");
        let m_static_sync = cls.add_methodref("pkg/ExcSyncCases", "alwaysStaticSync", "()V");

        // mayThrowBeforeSync(boolean b): if (b) throw new RuntimeException(); lock.lock(); return;
        // Normal returns ALL lock (FLAG_MUST_SYNC), but exceptional path throws before locking!
        let mut may_throw_code = vec![0x1A]; // iload_0
        emit_branch_i16(&mut may_throw_code, OP_IFEQ, 11); // -> bci 12
        emit_u16_op(&mut may_throw_code, OP_NEW, ex_cls);
        may_throw_code.push(OP_DUP);
        emit_u16_op(&mut may_throw_code, OP_INVOKESPECIAL, ex_init);
        may_throw_code.push(OP_ATHROW); // bci 11
        // bci 12:
        may_throw_code.push(OP_ACONST_NULL);
        emit_u16_op(&mut may_throw_code, OP_INVOKEINTERFACE, m_lock);
        may_throw_code.push(1);
        may_throw_code.push(0);
        may_throw_code.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "mayThrowBeforeSync",
            "(Z)V",
            Some(may_throw_code),
        );

        // alwaysStaticSync(): static synchronized -> must_sync AND must_sync_exc!
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC | ACC_SYNCHRONIZED,
            "alwaysStaticSync",
            "()V",
            Some(vec![OP_RETURN]),
        );

        // caughtNormalReturn(boolean b):
        //   try { mayThrowBeforeSync(b); } catch (Throwable) { pop; return; }
        //   return;
        // If exceptional edge were falsely sealed by FLAG_MUST_SYNC, this would look MUST_SYNC!
        // bci 0: iload_0; 1: invokestatic mayThrowBeforeSync; 4: return;
        // bci 5 (handler): pop; 6: return;
        let caught_code = vec![
            0x1A,
            OP_INVOKESTATIC,
            (m_may_throw >> 8) as u8,
            m_may_throw as u8,
            OP_RETURN,
            OP_POP,
            OP_RETURN,
        ];
        cls.add_method_full(
            ACC_PUBLIC | ACC_STATIC,
            "caughtNormalReturn",
            "(Z)V",
            4,
            4,
            Some(caught_code),
            vec![ExceptionHandler {
                start_pc: 0,
                end_pc: 4,
                handler_pc: 5,
                catch_type: None,
            }],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        // loopCallingCaughtNormalReturn(boolean b): while (true) { caughtNormalReturn(b); }
        let m_caught_ret = cls.add_methodref("pkg/ExcSyncCases", "caughtNormalReturn", "(Z)V");
        let mut loop_caught_ret = vec![0x1A];
        emit_u16_op(&mut loop_caught_ret, OP_INVOKESTATIC, m_caught_ret);
        emit_branch_i16(&mut loop_caught_ret, OP_GOTO, -4);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopCallingCaughtNormalReturn",
            "(Z)V",
            Some(loop_caught_ret),
        );

        // loopCallingMayThrowWithCatch(boolean b):
        //   loop (bci 0): try { mayThrowBeforeSync(b); } catch (Throwable) { pop; goto 0; }
        //   goto 0;
        // bci 0: iload_0; 1: invokestatic; 4: goto 0 (-4); 7 (handler): pop; 8: goto 0 (-8);
        let mut loop_catch_code = vec![0x1A];
        emit_u16_op(&mut loop_catch_code, OP_INVOKESTATIC, m_may_throw);
        emit_branch_i16(&mut loop_catch_code, OP_GOTO, -4);
        let h_pc = loop_catch_code.len() as u16;
        loop_catch_code.push(OP_POP);
        let b_pc = loop_catch_code.len() as i16;
        emit_branch_i16(&mut loop_catch_code, OP_GOTO, -b_pc);
        cls.add_method_full(
            ACC_PUBLIC | ACC_STATIC,
            "loopCallingMayThrowWithCatch",
            "(Z)V",
            4,
            4,
            Some(loop_catch_code),
            vec![ExceptionHandler {
                start_pc: 0,
                end_pc: 4,
                handler_pc: h_pc,
                catch_type: None,
            }],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        // Negative control: loopCallingAlwaysStaticSyncWithCatch():
        //   loop: try { alwaysStaticSync(); } catch (Throwable) { pop; goto 0; }
        // `alwaysStaticSync` guarantees sync before any exit (normal and exc), so loop IS eliminated!
        let mut loop_always_sync = Vec::new();
        emit_u16_op(&mut loop_always_sync, OP_INVOKESTATIC, m_static_sync);
        emit_branch_i16(&mut loop_always_sync, OP_GOTO, -3);
        let h2_pc = loop_always_sync.len() as u16;
        loop_always_sync.push(OP_POP);
        let b2_pc = loop_always_sync.len() as i16;
        emit_branch_i16(&mut loop_always_sync, OP_GOTO, -b2_pc);
        cls.add_method_full(
            ACC_PUBLIC | ACC_STATIC,
            "loopCallingAlwaysStaticSyncWithCatch",
            "()V",
            4,
            4,
            Some(loop_always_sync),
            vec![ExceptionHandler {
                start_pc: 0,
                end_pc: 3,
                handler_pc: h2_pc,
                catch_type: None,
            }],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        let bytes = cls.build();
        let views = vec![parse_class(&bytes).unwrap()];
        let summary = compute_classpath_summary(&views, [42u8; 32]).unwrap();

        let caught_loop = find_method(&summary, "pkg/ExcSyncCases", "loopCallingCaughtNormalReturn");
        assert_ne!(
            caught_loop.flags & FLAG_HAS_YIELD_FREE_LOOP,
            0,
            "method catching exception from FLAG_MUST_SYNC callee to return normally must NOT be marked MUST_SYNC"
        );

        let try_loop = find_method(&summary, "pkg/ExcSyncCases", "loopCallingMayThrowWithCatch");
        assert_ne!(
            try_loop.flags & FLAG_HAS_YIELD_FREE_LOOP,
            0,
            "catch-loop over callee that may throw before syncing must retain FLAG_HAS_YIELD_FREE_LOOP"
        );

        let safe_loop = find_method(
            &summary,
            "pkg/ExcSyncCases",
            "loopCallingAlwaysStaticSyncWithCatch",
        );
        assert_eq!(
            safe_loop.flags & FLAG_HAS_YIELD_FREE_LOOP,
            0,
            "catch-loop over ACC_SYNCHRONIZED static method (sync before every exc exit) can eliminate loop"
        );
    }

    #[test]
    fn i_stat_03_plain_atomic_excluded_from_mandatory_sync() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        let mut cls = ClassBuilder::new("pkg/AtomicSyncCases");
        cls.access_flags(ACC_PUBLIC | ACC_FINAL);
        let m_get_plain = cls.add_methodref(
            "java/util/concurrent/atomic/AtomicBoolean",
            "getPlain",
            "()Z",
        );
        let m_set_plain = cls.add_methodref(
            "java/util/concurrent/atomic/AtomicBoolean",
            "setPlain",
            "(Z)V",
        );
        let m_get_opaque = cls.add_methodref(
            "java/util/concurrent/atomic/AtomicBoolean",
            "getOpaque",
            "()Z",
        );
        let m_get_strong = cls.add_methodref(
            "java/util/concurrent/atomic/AtomicBoolean",
            "get",
            "()Z",
        );
        let m_cas = cls.add_methodref(
            "java/util/concurrent/atomic/AtomicBoolean",
            "compareAndSet",
            "(ZZ)Z",
        );
        let m_plain_helper = cls.add_methodref(
            "pkg/AtomicSyncCases",
            "plainHelper",
            "(Ljava/util/concurrent/atomic/AtomicBoolean;)Z",
        );
        let m_cas_helper = cls.add_methodref(
            "pkg/AtomicSyncCases",
            "casHelper",
            "(Ljava/util/concurrent/atomic/AtomicBoolean;)Z",
        );

        // plainHelper(AtomicBoolean a): return a.getPlain(); -> no HAS_SYNC, reads shared.
        let mut ph = vec![OP_ALOAD_0];
        emit_u16_op(&mut ph, OP_INVOKEVIRTUAL, m_get_plain);
        ph.push(OP_IRETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "plainHelper",
            "(Ljava/util/concurrent/atomic/AtomicBoolean;)Z",
            Some(ph),
        );

        // loopGetPlain(AtomicBoolean a): while (!a.getPlain()) {} -> HAS_YIELD_FREE_LOOP, no HAS_SYNC.
        let mut lgp = vec![OP_ALOAD_0];
        emit_u16_op(&mut lgp, OP_INVOKEVIRTUAL, m_get_plain);
        emit_branch_i16(&mut lgp, OP_IFEQ, -4);
        lgp.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopGetPlain",
            "(Ljava/util/concurrent/atomic/AtomicBoolean;)V",
            Some(lgp),
        );

        // loopSetPlain(AtomicBoolean a): while (true) { a.setPlain(true); } -> HAS_YIELD_FREE_LOOP, WRITES_SHARED, no HAS_SYNC.
        let mut lsp = vec![OP_ALOAD_0, OP_ICONST_1];
        emit_u16_op(&mut lsp, OP_INVOKEVIRTUAL, m_set_plain);
        emit_branch_i16(&mut lsp, OP_GOTO, -5);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopSetPlain",
            "(Ljava/util/concurrent/atomic/AtomicBoolean;)V",
            Some(lsp),
        );

        // loopViaPlainHelper(AtomicBoolean a): while (!plainHelper(a)) {} -> HAS_YIELD_FREE_LOOP.
        let mut lph = vec![OP_ALOAD_0];
        emit_u16_op(&mut lph, OP_INVOKESTATIC, m_plain_helper);
        emit_branch_i16(&mut lph, OP_IFEQ, -4);
        lph.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopViaPlainHelper",
            "(Ljava/util/concurrent/atomic/AtomicBoolean;)V",
            Some(lph),
        );

        // loopGetOpaque(AtomicBoolean a): while (!a.getOpaque()) {} -> possible sync HAS_SYNC != 0,
        // NOT mandatory MUST_SYNC -> loop retains HAS_YIELD_FREE_LOOP!
        let mut lgo = vec![OP_ALOAD_0];
        emit_u16_op(&mut lgo, OP_INVOKEVIRTUAL, m_get_opaque);
        emit_branch_i16(&mut lgo, OP_IFEQ, -4);
        lgo.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopGetOpaque",
            "(Ljava/util/concurrent/atomic/AtomicBoolean;)V",
            Some(lgo),
        );

        // Strong controls: loopGetStrong(AtomicBoolean a) and casHelper / loopViaCasHelper.
        let mut lgs = vec![OP_ALOAD_0];
        emit_u16_op(&mut lgs, OP_INVOKEVIRTUAL, m_get_strong);
        emit_branch_i16(&mut lgs, OP_IFEQ, -4);
        lgs.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopGetStrong",
            "(Ljava/util/concurrent/atomic/AtomicBoolean;)V",
            Some(lgs),
        );

        let mut ch = vec![OP_ALOAD_0, OP_ICONST_0, OP_ICONST_1];
        emit_u16_op(&mut ch, OP_INVOKEVIRTUAL, m_cas);
        ch.push(OP_IRETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "casHelper",
            "(Ljava/util/concurrent/atomic/AtomicBoolean;)Z",
            Some(ch),
        );

        let mut lch = vec![OP_ALOAD_0];
        emit_u16_op(&mut lch, OP_INVOKESTATIC, m_cas_helper);
        emit_branch_i16(&mut lch, OP_IFEQ, -4);
        lch.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopViaCasHelper",
            "(Ljava/util/concurrent/atomic/AtomicBoolean;)V",
            Some(lch),
        );

        let bytes = cls.build();
        let views = vec![parse_class(&bytes).unwrap()];
        let summary = compute_classpath_summary(&views, [43u8; 32]).unwrap();

        let ph_m = find_method(&summary, "pkg/AtomicSyncCases", "plainHelper");
        assert_eq!(ph_m.flags & FLAG_HAS_SYNC, 0);
        assert_ne!(ph_m.flags & FLAG_READS_SHARED, 0);

        let lgp_m = find_method(&summary, "pkg/AtomicSyncCases", "loopGetPlain");
        assert_eq!(lgp_m.flags & FLAG_HAS_SYNC, 0);
        assert_ne!(lgp_m.flags & FLAG_HAS_YIELD_FREE_LOOP, 0);

        let lsp_m = find_method(&summary, "pkg/AtomicSyncCases", "loopSetPlain");
        assert_eq!(lsp_m.flags & FLAG_HAS_SYNC, 0);
        assert_ne!(lsp_m.flags & FLAG_WRITES_SHARED, 0);
        assert_ne!(lsp_m.flags & FLAG_HAS_YIELD_FREE_LOOP, 0);

        let lph_m = find_method(&summary, "pkg/AtomicSyncCases", "loopViaPlainHelper");
        assert_ne!(lph_m.flags & FLAG_HAS_YIELD_FREE_LOOP, 0);

        let lgo_m = find_method(&summary, "pkg/AtomicSyncCases", "loopGetOpaque");
        assert_ne!(lgo_m.flags & FLAG_HAS_SYNC, 0);
        assert_ne!(
            lgo_m.flags & FLAG_HAS_YIELD_FREE_LOOP,
            0,
            "weak getOpaque must record possible sync without suppressing yield-free loop"
        );

        let lgs_m = find_method(&summary, "pkg/AtomicSyncCases", "loopGetStrong");
        assert_ne!(lgs_m.flags & FLAG_HAS_SYNC, 0);
        assert_eq!(lgs_m.flags & FLAG_HAS_YIELD_FREE_LOOP, 0);

        let lch_m = find_method(&summary, "pkg/AtomicSyncCases", "loopViaCasHelper");
        assert_ne!(lch_m.flags & FLAG_HAS_SYNC, 0);
        assert_eq!(lch_m.flags & FLAG_HAS_YIELD_FREE_LOOP, 0);
    }

    #[test]
    fn i_stat_04_tightened_jdk_purity_callbacks_and_builder_confinement() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        // Pure and Impure user types for String.valueOf(Object) & StringBuilder.append(Object) callbacks.
        let mut pure_leaf = ClassBuilder::new("pkg/SbPureLeaf");
        pure_leaf.access_flags(ACC_PUBLIC | ACC_FINAL);
        pure_leaf.add_method(
            ACC_PUBLIC,
            "toString",
            "()Ljava/lang/String;",
            Some(vec![OP_ACONST_NULL, OP_ARETURN]),
        );
        let pure_leaf_bytes = pure_leaf.build();

        let mut imp_leaf = ClassBuilder::new("pkg/SbImpureLeaf");
        imp_leaf.access_flags(ACC_PUBLIC | ACC_FINAL);
        imp_leaf.add_field(ACC_PUBLIC | ACC_STATIC, "leaked", "Ljava/lang/Object;");
        let imp_leaked = imp_leaf.add_fieldref("pkg/SbImpureLeaf", "leaked", "Ljava/lang/Object;");
        let imp_nano = imp_leaf.add_methodref("java/lang/System", "nanoTime", "()J");
        let mut imp_ts = Vec::new();
        emit_u16_op(&mut imp_ts, OP_INVOKESTATIC, imp_nano);
        imp_ts.push(OP_POP2);
        imp_ts.push(OP_ALOAD_0);
        emit_u16_op(&mut imp_ts, OP_PUTSTATIC, imp_leaked);
        imp_ts.push(OP_ACONST_NULL);
        imp_ts.push(OP_ARETURN);
        imp_leaf.add_method(ACC_PUBLIC, "toString", "()Ljava/lang/String;", Some(imp_ts));
        let imp_leaf_bytes = imp_leaf.build();

        let mut cls = ClassBuilder::new("pkg/JdkPurityCases");
        cls.access_flags(ACC_PUBLIC | ACC_FINAL);
        let m_strict_rand = cls.add_methodref("java/lang/StrictMath", "random", "()D");
        let m_strict_abs = cls.add_methodref("java/lang/StrictMath", "abs", "(D)D");
        let m_str_val_obj =
            cls.add_methodref("java/lang/String", "valueOf", "(Ljava/lang/Object;)Ljava/lang/String;");
        let m_str_lower =
            cls.add_methodref("java/lang/String", "toLowerCase", "()Ljava/lang/String;");
        let m_num_int = cls.add_methodref("java/lang/Number", "intValue", "()I");

        let sb_cls = cls.add_class("java/lang/StringBuilder");
        let m_sb_init = cls.add_methodref("java/lang/StringBuilder", "<init>", "()V");
        let m_sb_app_str = cls.add_methodref(
            "java/lang/StringBuilder",
            "append",
            "(Ljava/lang/String;)Ljava/lang/StringBuilder;",
        );
        let m_sb_app_i = cls.add_methodref(
            "java/lang/StringBuilder",
            "append",
            "(I)Ljava/lang/StringBuilder;",
        );
        let m_sb_app_obj = cls.add_methodref(
            "java/lang/StringBuilder",
            "append",
            "(Ljava/lang/Object;)Ljava/lang/StringBuilder;",
        );
        let m_sb_ts =
            cls.add_methodref("java/lang/StringBuilder", "toString", "()Ljava/lang/String;");

        let sbuf_cls = cls.add_class("java/lang/StringBuffer");
        let m_sbuf_init = cls.add_methodref("java/lang/StringBuffer", "<init>", "()V");
        let m_sbuf_app_str = cls.add_methodref(
            "java/lang/StringBuffer",
            "append",
            "(Ljava/lang/String;)Ljava/lang/StringBuffer;",
        );
        let m_sbuf_ts =
            cls.add_methodref("java/lang/StringBuffer", "toString", "()Ljava/lang/String;");

        // 1. strictMathRandom() -> FLAG_HAS_ENV_OR_CLOCK != 0
        let mut c_rand = Vec::new();
        emit_u16_op(&mut c_rand, OP_INVOKESTATIC, m_strict_rand);
        c_rand.push(0xAF); // dreturn
        cls.add_method(ACC_PUBLIC | ACC_STATIC, "strictMathRandom", "()D", Some(c_rand));

        // 2. strictMathAbs(double d) -> pure!
        let mut c_abs = vec![0x26]; // dload_0
        emit_u16_op(&mut c_abs, OP_INVOKESTATIC, m_strict_abs);
        c_abs.push(0xAF);
        cls.add_method(ACC_PUBLIC | ACC_STATIC, "strictMathAbs", "(D)D", Some(c_abs));

        // 3. valueOfPure(SbPureLeaf x) -> pure & no escape
        let mut c_vop = vec![OP_ALOAD_0];
        emit_u16_op(&mut c_vop, OP_INVOKESTATIC, m_str_val_obj);
        c_vop.push(OP_ARETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "valueOfPure",
            "(Lpkg/SbPureLeaf;)Ljava/lang/String;",
            Some(c_vop),
        );

        // 4. valueOfImpure(SbImpureLeaf x) -> FLAG_HAS_ENV_OR_CLOCK | FLAG_WRITES_SHARED + arg0 escape
        let mut c_voi = vec![OP_ALOAD_0];
        emit_u16_op(&mut c_voi, OP_INVOKESTATIC, m_str_val_obj);
        c_voi.push(OP_ARETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "valueOfImpure",
            "(Lpkg/SbImpureLeaf;)Ljava/lang/String;",
            Some(c_voi),
        );

        // 5. stringLower(String s): s.toLowerCase() -> locale-dependent, NOT pure!
        let mut c_low = vec![OP_ALOAD_0];
        emit_u16_op(&mut c_low, OP_INVOKEVIRTUAL, m_str_lower);
        c_low.push(OP_ARETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "stringLower",
            "(Ljava/lang/String;)Ljava/lang/String;",
            Some(c_low),
        );

        // 6. openNumber(Number n): n.intValue() -> open-world non-final Number, NOT pure!
        let mut c_num = vec![OP_ALOAD_0];
        emit_u16_op(&mut c_num, OP_INVOKEVIRTUAL, m_num_int);
        c_num.push(OP_IRETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "openNumber",
            "(Ljava/lang/Number;)I",
            Some(c_num),
        );

        // 7. confinedBuilder(String s): new StringBuilder().append(s).append(1).toString() -> pure!
        let mut c_cb = Vec::new();
        emit_u16_op(&mut c_cb, OP_NEW, sb_cls);
        c_cb.push(OP_DUP);
        emit_u16_op(&mut c_cb, OP_INVOKESPECIAL, m_sb_init);
        c_cb.push(OP_ALOAD_0);
        emit_u16_op(&mut c_cb, OP_INVOKEVIRTUAL, m_sb_app_str);
        c_cb.push(OP_ICONST_1);
        emit_u16_op(&mut c_cb, OP_INVOKEVIRTUAL, m_sb_app_i);
        emit_u16_op(&mut c_cb, OP_INVOKEVIRTUAL, m_sb_ts);
        c_cb.push(OP_ARETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "confinedBuilder",
            "(Ljava/lang/String;)Ljava/lang/String;",
            Some(c_cb),
        );

        // 8. confinedBuffer(String s): new StringBuffer().append(s).toString() -> pure!
        let mut c_cbuf = Vec::new();
        emit_u16_op(&mut c_cbuf, OP_NEW, sbuf_cls);
        c_cbuf.push(OP_DUP);
        emit_u16_op(&mut c_cbuf, OP_INVOKESPECIAL, m_sbuf_init);
        c_cbuf.push(OP_ALOAD_0);
        emit_u16_op(&mut c_cbuf, OP_INVOKEVIRTUAL, m_sbuf_app_str);
        emit_u16_op(&mut c_cbuf, OP_INVOKEVIRTUAL, m_sbuf_ts);
        c_cbuf.push(OP_ARETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "confinedBuffer",
            "(Ljava/lang/String;)Ljava/lang/String;",
            Some(c_cbuf),
        );

        // 9. mutateParamBuilder(StringBuilder sb, String s): sb.append(s); -> READS_SHARED | WRITES_SHARED!
        let mut c_pb = vec![OP_ALOAD_0, OP_ALOAD_1];
        emit_u16_op(&mut c_pb, OP_INVOKEVIRTUAL, m_sb_app_str);
        c_pb.push(OP_POP);
        c_pb.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "mutateParamBuilder",
            "(Ljava/lang/StringBuilder;Ljava/lang/String;)V",
            Some(c_pb),
        );

        // 10. mutateParamBuffer(StringBuffer sb, String s): sb.append(s); -> READS_SHARED | WRITES_SHARED | HAS_SYNC!
        let mut c_pbuf = vec![OP_ALOAD_0, OP_ALOAD_1];
        emit_u16_op(&mut c_pbuf, OP_INVOKEVIRTUAL, m_sbuf_app_str);
        c_pbuf.push(OP_POP);
        c_pbuf.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "mutateParamBuffer",
            "(Ljava/lang/StringBuffer;Ljava/lang/String;)V",
            Some(c_pbuf),
        );

        // 11. mutateAndReturnBuilder(String s): return new StringBuilder().append(s); -> WRITES_SHARED!
        let mut c_ret_b = Vec::new();
        emit_u16_op(&mut c_ret_b, OP_NEW, sb_cls);
        c_ret_b.push(OP_DUP);
        emit_u16_op(&mut c_ret_b, OP_INVOKESPECIAL, m_sb_init);
        c_ret_b.push(OP_ALOAD_0);
        emit_u16_op(&mut c_ret_b, OP_INVOKEVIRTUAL, m_sb_app_str);
        c_ret_b.push(OP_ARETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "mutateAndReturnBuilder",
            "(Ljava/lang/String;)Ljava/lang/StringBuilder;",
            Some(c_ret_b),
        );

        // 12. builderAppendImpureObj(SbImpureLeaf x): new StringBuilder().append((Object) x).toString() -> impure!
        let mut c_bimp = Vec::new();
        emit_u16_op(&mut c_bimp, OP_NEW, sb_cls);
        c_bimp.push(OP_DUP);
        emit_u16_op(&mut c_bimp, OP_INVOKESPECIAL, m_sb_init);
        c_bimp.push(OP_ALOAD_0);
        emit_u16_op(&mut c_bimp, OP_INVOKEVIRTUAL, m_sb_app_obj);
        emit_u16_op(&mut c_bimp, OP_INVOKEVIRTUAL, m_sb_ts);
        c_bimp.push(OP_ARETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "builderAppendImpureObj",
            "(Lpkg/SbImpureLeaf;)Ljava/lang/String;",
            Some(c_bimp),
        );

        let caller_bytes = cls.build();
        let views = vec![
            parse_class(&pure_leaf_bytes).unwrap(),
            parse_class(&imp_leaf_bytes).unwrap(),
            parse_class(&caller_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [44u8; 32]).unwrap();

        let rand_m = find_method(&summary, "pkg/JdkPurityCases", "strictMathRandom");
        assert!(!is_pure_method_flags(rand_m.flags));
        assert_ne!(rand_m.flags & FLAG_HAS_ENV_OR_CLOCK, 0);

        let abs_m = find_method(&summary, "pkg/JdkPurityCases", "strictMathAbs");
        assert!(is_pure_method_flags(abs_m.flags));

        let vop_m = find_method(&summary, "pkg/JdkPurityCases", "valueOfPure");
        assert!(is_pure_method_flags(vop_m.flags), "{:?}", vop_m);
        assert_eq!(vop_m.flags & FLAG_ARG_ESCAPE_MASK, 0);

        let voi_m = find_method(&summary, "pkg/JdkPurityCases", "valueOfImpure");
        assert_ne!(voi_m.flags & FLAG_HAS_ENV_OR_CLOCK, 0);
        assert_ne!(voi_m.flags & FLAG_WRITES_SHARED, 0);
        assert_ne!(voi_m.flags & (1u16 << 6), 0);

        assert!(!is_pure_method_flags(
            find_method(&summary, "pkg/JdkPurityCases", "stringLower").flags
        ));
        assert!(!is_pure_method_flags(
            find_method(&summary, "pkg/JdkPurityCases", "openNumber").flags
        ));

        let cb_m = find_method(&summary, "pkg/JdkPurityCases", "confinedBuilder");
        assert!(is_pure_method_flags(cb_m.flags), "{:?}", cb_m);

        let cbuf_m = find_method(&summary, "pkg/JdkPurityCases", "confinedBuffer");
        assert!(is_pure_method_flags(cbuf_m.flags), "{:?}", cbuf_m);

        let pb_m = find_method(&summary, "pkg/JdkPurityCases", "mutateParamBuilder");
        assert_ne!(pb_m.flags & FLAG_READS_SHARED, 0);
        assert_ne!(pb_m.flags & FLAG_WRITES_SHARED, 0);

        let pbuf_m = find_method(&summary, "pkg/JdkPurityCases", "mutateParamBuffer");
        assert_ne!(pbuf_m.flags & FLAG_READS_SHARED, 0);
        assert_ne!(pbuf_m.flags & FLAG_WRITES_SHARED, 0);
        assert_ne!(pbuf_m.flags & FLAG_HAS_SYNC, 0);

        let ret_b_m = find_method(&summary, "pkg/JdkPurityCases", "mutateAndReturnBuilder");
        assert_ne!(ret_b_m.flags & FLAG_WRITES_SHARED, 0);

        let bimp_m = find_method(&summary, "pkg/JdkPurityCases", "builderAppendImpureObj");
        assert_ne!(bimp_m.flags & FLAG_HAS_ENV_OR_CLOCK, 0);
        assert_ne!(bimp_m.flags & FLAG_WRITES_SHARED, 0);
        assert_ne!(bimp_m.flags & (1u16 << 6), 0);
    }

    #[test]
    fn i_stat_05_clinit_propagation_and_self_init_exclusion() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        // InitHost.<clinit> is synchronized AND calls System.nanoTime() -> FLAG_HAS_ENV_OR_CLOCK | FLAG_HAS_SYNC.
        let mut host = ClassBuilder::new("pkg/InitHost");
        host.access_flags(ACC_PUBLIC);
        host.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "STATIC_F", "I");
        host.add_field(ACC_PUBLIC | ACC_STATIC, "MUT_F", "I");
        let h_nano = host.add_methodref("java/lang/System", "nanoTime", "()J");
        let h_obj_init = host.add_methodref("java/lang/Object", "<init>", "()V");
        let h_static_f = host.add_fieldref("pkg/InitHost", "STATIC_F", "I");
        let h_helper = host.add_methodref("pkg/InitHost", "helper", "()V");
        let h_cls = host.add_class("pkg/InitHost");

        let mut h_clinit = Vec::new();
        emit_u16_op(&mut h_clinit, OP_INVOKESTATIC, h_nano);
        h_clinit.push(OP_POP2);
        h_clinit.push(OP_RETURN);
        host.add_method(
            ACC_STATIC | ACC_SYNCHRONIZED,
            "<clinit>",
            "()V",
            Some(h_clinit),
        );
        let mut h_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut h_init, OP_INVOKESPECIAL, h_obj_init);
        h_init.push(OP_RETURN);
        host.add_method(ACC_PUBLIC, "<init>", "()V", Some(h_init));
        host.add_method(ACC_PUBLIC | ACC_STATIC, "helper", "()V", Some(vec![OP_RETURN]));

        // InitHost.selfAccess(): reads STATIC_F, calls helper(), new InitHost() -> InitHost is ALREADY initialized!
        let mut self_acc = Vec::new();
        emit_u16_op(&mut self_acc, OP_GETSTATIC, h_static_f);
        emit_u16_op(&mut self_acc, OP_INVOKESTATIC, h_helper);
        emit_u16_op(&mut self_acc, OP_NEW, h_cls);
        self_acc.push(OP_POP);
        self_acc.push(OP_IRETURN);
        host.add_method(ACC_PUBLIC | ACC_STATIC, "selfAccess", "()I", Some(self_acc));
        let host_bytes = host.build();

        // InitSub extends InitHost (has NO <clinit> of its own):
        // subReadInherited(): reads InitSub.STATIC_F (declared on super InitHost) -> both InitSub and InitHost already initialized!
        let mut sub = ClassBuilder::new("pkg/InitSub");
        sub.access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("pkg/InitHost"));
        let s_host_init = sub.add_methodref("pkg/InitHost", "<init>", "()V");
        let s_static_f_via_sub = sub.add_fieldref("pkg/InitSub", "STATIC_F", "I");
        let mut s_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut s_init, OP_INVOKESPECIAL, s_host_init);
        s_init.push(OP_RETURN);
        sub.add_method(ACC_PUBLIC, "<init>", "()V", Some(s_init));
        let mut s_read = Vec::new();
        emit_u16_op(&mut s_read, OP_GETSTATIC, s_static_f_via_sub);
        s_read.push(OP_IRETURN);
        sub.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "subReadInherited",
            "()I",
            Some(s_read),
        );
        let sub_bytes = sub.build();

        // TriggerCaller (unrelated class): tests GETSTATIC, PUTSTATIC, INVOKESTATIC, NEW + loop.
        let mut caller = ClassBuilder::new("pkg/TriggerCaller");
        caller.access_flags(ACC_PUBLIC | ACC_FINAL);
        let c_get_via_sub = caller.add_fieldref("pkg/InitSub", "STATIC_F", "I");
        let c_put_host = caller.add_fieldref("pkg/InitHost", "MUT_F", "I");
        let c_invoke_via_sub = caller.add_methodref("pkg/InitSub", "helper", "()V");
        let c_new_sub = caller.add_class("pkg/InitSub");
        let c_helper = caller.add_methodref("pkg/InitHost", "helper", "()V");

        let mut c_gs = Vec::new();
        emit_u16_op(&mut c_gs, OP_GETSTATIC, c_get_via_sub);
        c_gs.push(OP_IRETURN);
        caller.add_method(ACC_PUBLIC | ACC_STATIC, "viaGetStatic", "()I", Some(c_gs));

        let mut c_ps = vec![OP_ICONST_1];
        emit_u16_op(&mut c_ps, OP_PUTSTATIC, c_put_host);
        c_ps.push(OP_RETURN);
        caller.add_method(ACC_PUBLIC | ACC_STATIC, "viaPutStatic", "()V", Some(c_ps));

        let mut c_is = Vec::new();
        emit_u16_op(&mut c_is, OP_INVOKESTATIC, c_invoke_via_sub);
        c_is.push(OP_RETURN);
        caller.add_method(ACC_PUBLIC | ACC_STATIC, "viaInvokeStatic", "()V", Some(c_is));

        let mut c_new = Vec::new();
        emit_u16_op(&mut c_new, OP_NEW, c_new_sub);
        c_new.push(OP_POP);
        c_new.push(OP_RETURN);
        caller.add_method(ACC_PUBLIC | ACC_STATIC, "viaNewSub", "()V", Some(c_new));

        // loopCallingHelper(): InitHost.<clinit> is synchronized, yet runs only ONCE, so caller
        // loop must STILL keep FLAG_HAS_YIELD_FREE_LOOP!
        let mut c_loop = Vec::new();
        emit_u16_op(&mut c_loop, OP_INVOKESTATIC, c_helper);
        emit_branch_i16(&mut c_loop, OP_GOTO, -3);
        caller.add_method(ACC_PUBLIC | ACC_STATIC, "loopCallingHelper", "()V", Some(c_loop));

        let caller_bytes = caller.build();
        let views = vec![
            parse_class(&host_bytes).unwrap(),
            parse_class(&sub_bytes).unwrap(),
            parse_class(&caller_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [45u8; 32]).unwrap();

        let self_m = find_method(&summary, "pkg/InitHost", "selfAccess");
        assert_eq!(
            self_m.flags & FLAG_HAS_ENV_OR_CLOCK,
            0,
            "methods inside InitHost must skip redundant self <clinit>"
        );
        let sub_m = find_method(&summary, "pkg/InitSub", "subReadInherited");
        assert_eq!(
            sub_m.flags & FLAG_HAS_ENV_OR_CLOCK,
            0,
            "methods inside subclass InitSub must skip already-initialized super <clinit>"
        );

        for name in ["viaGetStatic", "viaPutStatic", "viaInvokeStatic", "viaNewSub"] {
            let m = find_method(&summary, "pkg/TriggerCaller", name);
            assert_ne!(
                m.flags & FLAG_HAS_ENV_OR_CLOCK,
                0,
                "{name} must inherit possible declaring-class <clinit> effects"
            );
        }

        let loop_m = find_method(&summary, "pkg/TriggerCaller", "loopCallingHelper");
        assert_ne!(
            loop_m.flags & FLAG_HAS_YIELD_FREE_LOOP,
            0,
            "<clinit> executes once and must NOT suppress yield-free loop via FLAG_MUST_SYNC"
        );
    }

    #[test]
    fn i_stat_22_single_classpath_scan_in_summary_cache() {
        use std::cell::Cell;

        let dir = tempdir().unwrap();
        let classes_dir = dir.path().join("classes");
        let pkg_dir = classes_dir.join("pkg");
        fs::create_dir_all(&pkg_dir).unwrap();

        let cls = build_test_class(
            ACC_PUBLIC | ACC_FINAL,
            "pkg/SingleScan",
            Some("java/lang/Object"),
            &[],
            &[],
            &[MiniMethod {
                access_flags: ACC_PUBLIC | ACC_STATIC,
                name: "ping",
                descriptor: "()V",
                code: Some(vec![OP_RETURN]),
            }],
            MiniCp::new(),
        );
        fs::write(pkg_dir.join("SingleScan.class"), cls).unwrap();
        let cache_path = dir.path().join(".rewind").join("class-summary-v1.bin");
        let entries = vec![classes_dir];

        let scans = Cell::new(0usize);
        let s1 = load_or_compute_summary_cache_with(&entries, &cache_path, |e| {
            scans.set(scans.get() + 1);
            scan_classpath(e)
        })
        .unwrap();
        assert_eq!(scans.get(), 1, "cache miss must scan classpath once");

        let s2 = load_or_compute_summary_cache_with(&entries, &cache_path, |e| {
            scans.set(scans.get() + 1);
            scan_classpath(e)
        })
        .unwrap();
        assert_eq!(scans.get(), 2, "cache hit must scan classpath once");
        assert_eq!(s1, s2);
    }

    #[test]
    fn j_stat_01_clinit_initializes_default_superinterfaces_and_bumps_version() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        assert!(
            SUMMARY_VERSION >= 3,
            "SUMMARY_VERSION must be bumped to 3 to invalidate v2 persisted summaries"
        );

        // RootDefaultIface: declares a default method AND <clinit> calling System.nanoTime() -> FLAG_HAS_ENV_OR_CLOCK.
        let mut root_iface = ClassBuilder::new("pkg/RootDefaultIface");
        root_iface.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        root_iface.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "ROOT_VAL", "I");
        let r_nano = root_iface.add_methodref("java/lang/System", "nanoTime", "()J");
        let mut r_clinit = Vec::new();
        emit_u16_op(&mut r_clinit, OP_INVOKESTATIC, r_nano);
        r_clinit.push(OP_POP2);
        r_clinit.push(OP_RETURN);
        root_iface.add_method(ACC_STATIC, "<clinit>", "()V", Some(r_clinit));
        root_iface.add_method(ACC_PUBLIC, "defaultWork", "()V", Some(vec![OP_RETURN]));
        root_iface.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "rootStaticHelper",
            "()V",
            Some(vec![OP_RETURN]),
        );
        let root_iface_bytes = root_iface.build();

        // MidAbstractIface extends RootDefaultIface: NO default methods, <clinit> synchronizes on class -> FLAG_HAS_SYNC.
        let mut mid_iface = ClassBuilder::new("pkg/MidAbstractIface");
        mid_iface
            .access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT)
            .add_interface("pkg/RootDefaultIface");
        mid_iface.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "MID_VAL", "I");
        let mid_cls = mid_iface.add_class("pkg/MidAbstractIface");
        let mut m_clinit = vec![OP_LDC_W];
        m_clinit.extend_from_slice(&mid_cls.to_be_bytes());
        m_clinit.push(OP_DUP);
        m_clinit.push(OP_MONITORENTER);
        m_clinit.push(OP_MONITOREXIT);
        m_clinit.push(OP_RETURN);
        mid_iface.add_method(ACC_STATIC, "<clinit>", "()V", Some(m_clinit));
        mid_iface.add_method(ACC_PUBLIC | ACC_ABSTRACT, "mustDo", "()V", None);
        mid_iface.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "midStaticHelper",
            "()V",
            Some(vec![OP_RETURN]),
        );
        let mid_iface_bytes = mid_iface.build();

        // PureNoDefaultIface: NO default methods, <clinit> writes shared static field -> FLAG_WRITES_SHARED.
        let mut pure_iface = ClassBuilder::new("pkg/PureNoDefaultIface");
        pure_iface.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        pure_iface.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "PURE_VAL", "I");
        let mut sink_cls = ClassBuilder::new("pkg/ClinitSink");
        sink_cls.access_flags(ACC_PUBLIC | ACC_FINAL);
        sink_cls.add_field(ACC_PUBLIC | ACC_STATIC, "COUNT", "I");
        sink_cls.add_method(ACC_PUBLIC | ACC_STATIC, "touch", "()V", Some(vec![OP_RETURN]));
        let sink_bytes = sink_cls.build();
        let p_sink = pure_iface.add_fieldref("pkg/ClinitSink", "COUNT", "I");
        let mut p_clinit = vec![OP_ICONST_1];
        emit_u16_op(&mut p_clinit, OP_PUTSTATIC, p_sink);
        p_clinit.push(OP_RETURN);
        pure_iface.add_method(ACC_STATIC, "<clinit>", "()V", Some(p_clinit));
        let pure_iface_bytes = pure_iface.build();

        // BaseImpl implements MidAbstractIface, PureNoDefaultIface (no <clinit> of its own).
        let mut base_impl = ClassBuilder::new("pkg/BaseImpl");
        base_impl
            .access_flags(ACC_PUBLIC)
            .add_interface("pkg/MidAbstractIface")
            .add_interface("pkg/PureNoDefaultIface");
        let bi_obj_init = base_impl.add_methodref("java/lang/Object", "<init>", "()V");
        let mut bi_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut bi_init, OP_INVOKESPECIAL, bi_obj_init);
        bi_init.push(OP_RETURN);
        base_impl.add_method(ACC_PUBLIC, "<init>", "()V", Some(bi_init));
        base_impl.add_method(ACC_PUBLIC, "mustDo", "()V", Some(vec![OP_RETURN]));
        base_impl.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "baseStaticHelper",
            "()V",
            Some(vec![OP_RETURN]),
        );
        // BaseImpl.selfReadsDefaultIface(): RootDefaultIface was already initialized when BaseImpl initialized.
        let bi_root_helper =
            base_impl.add_methodref("pkg/RootDefaultIface", "rootStaticHelper", "()V");
        let mut bi_self_root = Vec::new();
        emit_u16_op(&mut bi_self_root, OP_INVOKESTATIC, bi_root_helper);
        bi_self_root.push(OP_RETURN);
        base_impl.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "selfReadsDefaultIface",
            "()V",
            Some(bi_self_root),
        );
        // BaseImpl.accessesMidIface(): MidAbstractIface has NO default method, so BaseImpl init did NOT initialize it.
        let bi_mid_helper =
            base_impl.add_methodref("pkg/MidAbstractIface", "midStaticHelper", "()V");
        let mut bi_self_mid = Vec::new();
        emit_u16_op(&mut bi_self_mid, OP_INVOKESTATIC, bi_mid_helper);
        bi_self_mid.push(OP_RETURN);
        base_impl.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "accessesMidIface",
            "()V",
            Some(bi_self_mid),
        );
        let base_impl_bytes = base_impl.build();

        // SubImpl extends BaseImpl (indirect class + indirect superinterface with default method).
        let mut sub_impl = ClassBuilder::new("pkg/SubImpl");
        sub_impl
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("pkg/BaseImpl"));
        let si_super_init = sub_impl.add_methodref("pkg/BaseImpl", "<init>", "()V");
        let mut si_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut si_init, OP_INVOKESPECIAL, si_super_init);
        si_init.push(OP_RETURN);
        sub_impl.add_method(ACC_PUBLIC, "<init>", "()V", Some(si_init));
        let sub_impl_bytes = sub_impl.build();

        // Caller: exercises new SubImpl, SubImpl.baseStaticHelper(), and direct MidAbstractIface.midStaticHelper().
        let mut caller = ClassBuilder::new("pkg/IfaceClinitCaller");
        caller.access_flags(ACC_PUBLIC | ACC_FINAL);
        let c_new_sub = caller.add_class("pkg/SubImpl");
        let c_sub_static = caller.add_methodref("pkg/SubImpl", "baseStaticHelper", "()V");
        let c_mid_static = caller.add_methodref("pkg/MidAbstractIface", "midStaticHelper", "()V");

        let mut c_new_code = Vec::new();
        emit_u16_op(&mut c_new_code, OP_NEW, c_new_sub);
        c_new_code.push(OP_POP);
        c_new_code.push(OP_RETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "viaNewSubImpl",
            "()V",
            Some(c_new_code),
        );

        let mut c_static_code = Vec::new();
        emit_u16_op(&mut c_static_code, OP_INVOKESTATIC, c_sub_static);
        c_static_code.push(OP_RETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "viaSubStatic",
            "()V",
            Some(c_static_code),
        );

        let mut c_mid_code = Vec::new();
        emit_u16_op(&mut c_mid_code, OP_INVOKESTATIC, c_mid_static);
        c_mid_code.push(OP_RETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "directMidInterface",
            "()V",
            Some(c_mid_code),
        );
        let caller_bytes = caller.build();

        let views = vec![
            parse_class(&sink_bytes).unwrap(),
            parse_class(&root_iface_bytes).unwrap(),
            parse_class(&mid_iface_bytes).unwrap(),
            parse_class(&pure_iface_bytes).unwrap(),
            parse_class(&base_impl_bytes).unwrap(),
            parse_class(&sub_impl_bytes).unwrap(),
            parse_class(&caller_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [99u8; 32]).unwrap();

        for name in ["viaNewSubImpl", "viaSubStatic"] {
            let m = find_method(&summary, "pkg/IfaceClinitCaller", name);
            assert_ne!(
                m.flags & FLAG_HAS_ENV_OR_CLOCK,
                0,
                "{name} must inherit <clinit> effects of transitive superinterface with default method"
            );
            assert_eq!(
                m.flags & (FLAG_HAS_SYNC | FLAG_WRITES_SHARED),
                0,
                "{name} must NOT initialize intermediate or pure-abstract interfaces without default methods"
            );
        }

        // Direct interface access initializes ONLY MidAbstractIface, NOT RootDefaultIface (JVMS §5.5).
        let direct_m = find_method(&summary, "pkg/IfaceClinitCaller", "directMidInterface");
        assert_ne!(
            direct_m.flags & FLAG_HAS_SYNC,
            0,
            "direct interface static call must initialize MidAbstractIface"
        );
        assert_eq!(
            direct_m.flags & FLAG_HAS_ENV_OR_CLOCK,
            0,
            "direct interface static call must NOT initialize superinterface RootDefaultIface"
        );

        // Self-init exclusion for default superinterfaces vs non-default superinterfaces:
        let self_root = find_method(&summary, "pkg/BaseImpl", "selfReadsDefaultIface");
        assert_eq!(
            self_root.flags & FLAG_HAS_ENV_OR_CLOCK,
            0,
            "BaseImpl already initialized RootDefaultIface before any method runs"
        );
        let self_mid = find_method(&summary, "pkg/BaseImpl", "accessesMidIface");
        assert_ne!(
            self_mid.flags & FLAG_HAS_SYNC,
            0,
            "BaseImpl did NOT initialize MidAbstractIface, so direct static call must record its <clinit>"
        );
    }

    #[test]
    fn k_stat_02_external_sync_by_owner_name_desc_and_version_4() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        assert!(
            SUMMARY_VERSION >= 4,
            "SUMMARY_VERSION must be bumped to >= 4 to invalidate v3 summaries"
        );

        let mut cls = ClassBuilder::new("pkg/LockSyncPrecisionCases");
        cls.access_flags(ACC_PUBLIC | ACC_FINAL);
        let m_rwl_read_lock = cls.add_methodref(
            "java/util/concurrent/locks/ReentrantReadWriteLock",
            "readLock",
            "()Ljava/util/concurrent/locks/ReentrantReadWriteLock$ReadLock;",
        );
        let m_rwl_write_lock = cls.add_methodref(
            "java/util/concurrent/locks/ReentrantReadWriteLock",
            "writeLock",
            "()Ljava/util/concurrent/locks/ReentrantReadWriteLock$WriteLock;",
        );
        let m_rwl_iface_read = cls.add_interface_methodref(
            "java/util/concurrent/locks/ReadWriteLock",
            "readLock",
            "()Ljava/util/concurrent/locks/Lock;",
        );
        let m_lock_trylock = cls.add_interface_methodref(
            "java/util/concurrent/locks/Lock",
            "tryLock",
            "()Z",
        );
        let m_lock_lock = cls.add_interface_methodref(
            "java/util/concurrent/locks/Lock",
            "lock",
            "()V",
        );
        let m_stamped_read_lock = cls.add_methodref(
            "java/util/concurrent/locks/StampedLock",
            "readLock",
            "()J",
        );
        let m_latch_timed_await = cls.add_methodref(
            "java/util/concurrent/CountDownLatch",
            "await",
            "(JLjava/util/concurrent/TimeUnit;)Z",
        );
        let m_thread_of_virtual = cls.add_methodref(
            "java/lang/Thread",
            "ofVirtual",
            "()Ljava/lang/Thread$Builder$OfVirtual;",
        );

        // loopReadingAccessor(ReentrantReadWriteLock rwl):
        //   while (rwl.readLock() == null) {}  // returns non-null Lock view; NO synchronization!
        let mut lra = vec![OP_ALOAD_0];
        emit_u16_op(&mut lra, OP_INVOKEVIRTUAL, m_rwl_read_lock);
        emit_branch_i16(&mut lra, OP_IFNULL, -4);
        lra.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopReadingAccessor",
            "(Ljava/util/concurrent/locks/ReentrantReadWriteLock;)V",
            Some(lra),
        );

        // writeLockAccessor(ReentrantReadWriteLock rwl): rwl.writeLock(); return;
        let mut wla = vec![OP_ALOAD_0];
        emit_u16_op(&mut wla, OP_INVOKEVIRTUAL, m_rwl_write_lock);
        wla.push(OP_POP);
        wla.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "writeLockAccessor",
            "(Ljava/util/concurrent/locks/ReentrantReadWriteLock;)V",
            Some(wla),
        );

        // ifaceReadLockAccessor(ReadWriteLock rwl): rwl.readLock(); return;
        let mut irla = vec![OP_ALOAD_0];
        emit_u16_op(&mut irla, OP_INVOKEINTERFACE, m_rwl_iface_read);
        irla.push(1);
        irla.push(0);
        irla.push(OP_POP);
        irla.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "ifaceReadLockAccessor",
            "(Ljava/util/concurrent/locks/ReadWriteLock;)V",
            Some(irla),
        );

        // loopTryLock(Lock l): while (!l.tryLock()) {} -> HAS_SYNC != 0, still HAS_YIELD_FREE_LOOP!
        let mut ltl = vec![OP_ALOAD_0];
        emit_u16_op(&mut ltl, OP_INVOKEINTERFACE, m_lock_trylock);
        ltl.push(1);
        ltl.push(0);
        emit_branch_i16(&mut ltl, OP_IFEQ, -6);
        ltl.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopTryLock",
            "(Ljava/util/concurrent/locks/Lock;)V",
            Some(ltl),
        );

        // loopLockMustSync(Lock l): while (true) { l.lock(); }
        let mut llms = vec![OP_ALOAD_0];
        emit_u16_op(&mut llms, OP_INVOKEINTERFACE, m_lock_lock);
        llms.push(1);
        llms.push(0);
        llms.push(OP_ICONST_0);
        emit_branch_i16(&mut llms, OP_IFEQ, -7);
        llms.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopLockMustSync",
            "(Ljava/util/concurrent/locks/Lock;)V",
            Some(llms),
        );

        // loopStampedReadLock(StampedLock sl): while (sl.readLock() == 0L) {} -> must_sync steals loop flag!
        let mut lsrl = vec![OP_ALOAD_0];
        emit_u16_op(&mut lsrl, OP_INVOKEVIRTUAL, m_stamped_read_lock);
        lsrl.push(OP_LCONST_0);
        lsrl.push(OP_LCMP);
        emit_branch_i16(&mut lsrl, OP_IFEQ, -6);
        lsrl.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopStampedReadLock",
            "(Ljava/util/concurrent/locks/StampedLock;)V",
            Some(lsrl),
        );

        // loopTimedLatchAwait(CountDownLatch latch): while (!latch.await(1L, null)) {} -> NOT must_sync!
        let mut lta = vec![OP_ALOAD_0, OP_LCONST_1, OP_ACONST_NULL];
        emit_u16_op(&mut lta, OP_INVOKEVIRTUAL, m_latch_timed_await);
        emit_branch_i16(&mut lta, OP_IFEQ, -6);
        lta.push(OP_RETURN);
        cls.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "loopTimedLatchAwait",
            "(Ljava/util/concurrent/CountDownLatch;)V",
            Some(lta),
        );

        // makeVirtualBuilder(): Thread.ofVirtual() -> NO sync!
        let mut mvb = Vec::new();
        emit_u16_op(&mut mvb, OP_INVOKESTATIC, m_thread_of_virtual);
        mvb.push(OP_POP);
        mvb.push(OP_RETURN);
        cls.add_method(ACC_PUBLIC | ACC_STATIC, "makeVirtualBuilder", "()V", Some(mvb));

        let bytes = cls.build();
        let views = vec![parse_class(&bytes).unwrap()];
        let summary = compute_classpath_summary(&views, [77u8; 32]).unwrap();

        let lra_m = find_method(&summary, "pkg/LockSyncPrecisionCases", "loopReadingAccessor");
        assert_eq!(
            lra_m.flags & FLAG_HAS_SYNC,
            0,
            "ReentrantReadWriteLock.readLock() accessor must NOT set FLAG_HAS_SYNC"
        );
        assert_ne!(
            lra_m.flags & FLAG_HAS_YIELD_FREE_LOOP,
            0,
            "loop calling only ReentrantReadWriteLock.readLock() must keep FLAG_HAS_YIELD_FREE_LOOP"
        );

        let wla_m = find_method(&summary, "pkg/LockSyncPrecisionCases", "writeLockAccessor");
        assert_eq!(wla_m.flags & FLAG_HAS_SYNC, 0);

        let irla_m = find_method(&summary, "pkg/LockSyncPrecisionCases", "ifaceReadLockAccessor");
        assert_eq!(irla_m.flags & FLAG_HAS_SYNC, 0);

        let ltl_m = find_method(&summary, "pkg/LockSyncPrecisionCases", "loopTryLock");
        assert_ne!(ltl_m.flags & FLAG_HAS_SYNC, 0);
        assert_ne!(
            ltl_m.flags & FLAG_HAS_YIELD_FREE_LOOP,
            0,
            "Lock.tryLock() is conditional and must NOT seal yield-free loop"
        );

        let llms_m = find_method(&summary, "pkg/LockSyncPrecisionCases", "loopLockMustSync");
        assert_ne!(llms_m.flags & FLAG_HAS_SYNC, 0);
        assert_eq!(
            llms_m.flags & FLAG_HAS_YIELD_FREE_LOOP,
            0,
            "Lock.lock() guarantees sync on normal return and seals loop"
        );

        let lsrl_m = find_method(&summary, "pkg/LockSyncPrecisionCases", "loopStampedReadLock");
        assert_ne!(lsrl_m.flags & FLAG_HAS_SYNC, 0);
        assert_eq!(
            lsrl_m.flags & FLAG_HAS_YIELD_FREE_LOOP,
            0,
            "StampedLock.readLock()J acquires the lock and must seal loop"
        );

        let lta_m = find_method(&summary, "pkg/LockSyncPrecisionCases", "loopTimedLatchAwait");
        assert_ne!(lta_m.flags & FLAG_HAS_SYNC, 0);
        assert_ne!(
            lta_m.flags & FLAG_HAS_YIELD_FREE_LOOP,
            0,
            "timed CountDownLatch.await may return false without syncing"
        );

        let mvb_m = find_method(&summary, "pkg/LockSyncPrecisionCases", "makeVirtualBuilder");
        assert_eq!(mvb_m.flags & FLAG_HAS_SYNC, 0);
    }

    #[test]
    fn k_stat_03_throwable_cause_ctor_is_not_pure_and_tracks_tostring_callback() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        let mut bad_cause = ClassBuilder::new("pkg/BadCauseThrowable");
        bad_cause.super_class(Some("java/lang/RuntimeException"));
        bad_cause.access_flags(ACC_PUBLIC | ACC_FINAL);
        bad_cause.add_field(ACC_PUBLIC | ACC_STATIC, "leaked", "Ljava/lang/Object;");
        let f_leaked = bad_cause.add_fieldref("pkg/BadCauseThrowable", "leaked", "Ljava/lang/Object;");
        let m_nano = bad_cause.add_methodref("java/lang/System", "nanoTime", "()J");
        let mut bc_ts = Vec::new();
        emit_u16_op(&mut bc_ts, OP_INVOKESTATIC, m_nano);
        bc_ts.push(OP_POP2);
        bc_ts.push(OP_ALOAD_0);
        emit_u16_op(&mut bc_ts, OP_PUTSTATIC, f_leaked);
        bc_ts.push(OP_LDC);
        let c_str = bad_cause.add_string("bad");
        bc_ts.push(c_str as u8);
        bc_ts.push(OP_ARETURN);
        bad_cause.add_method(
            ACC_PUBLIC,
            "toString",
            "()Ljava/lang/String;",
            Some(bc_ts),
        );
        let bad_cause_bytes = bad_cause.build();

        let mut pure_cause = ClassBuilder::new("pkg/PureCauseThrowable");
        pure_cause.super_class(Some("java/lang/RuntimeException"));
        pure_cause.access_flags(ACC_PUBLIC | ACC_FINAL);
        let c_pure = pure_cause.add_string("pure");
        pure_cause.add_method(
            ACC_PUBLIC,
            "toString",
            "()Ljava/lang/String;",
            Some(vec![OP_LDC, c_pure as u8, OP_ARETURN]),
        );
        let pure_cause_bytes = pure_cause.build();

        let mut caller = ClassBuilder::new("pkg/ThrowableCauseCases");
        caller.access_flags(ACC_PUBLIC | ACC_FINAL);
        let c_thr = caller.add_class("java/lang/Throwable");
        let m_thr_cause = caller.add_methodref(
            "java/lang/Throwable",
            "<init>",
            "(Ljava/lang/Throwable;)V",
        );
        let m_thr_msg_cause = caller.add_methodref(
            "java/lang/Throwable",
            "<init>",
            "(Ljava/lang/String;Ljava/lang/Throwable;)V",
        );
        let c_msg = caller.add_string("msg");

        // wrapCause(Throwable c): return new Throwable(c);
        let mut wc = Vec::new();
        emit_u16_op(&mut wc, OP_NEW, c_thr);
        wc.push(OP_DUP);
        wc.push(OP_ALOAD_0);
        emit_u16_op(&mut wc, OP_INVOKESPECIAL, m_thr_cause);
        wc.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "wrapCause",
            "(Ljava/lang/Throwable;)Ljava/lang/Throwable;",
            Some(wc),
        );

        // wrapPureConcrete(PureCauseThrowable c): return new Throwable(c); -> STILL NOT pure!
        let mut wpc = Vec::new();
        emit_u16_op(&mut wpc, OP_NEW, c_thr);
        wpc.push(OP_DUP);
        wpc.push(OP_ALOAD_0);
        emit_u16_op(&mut wpc, OP_INVOKESPECIAL, m_thr_cause);
        wpc.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "wrapPureConcrete",
            "(Lpkg/PureCauseThrowable;)Ljava/lang/Throwable;",
            Some(wpc),
        );

        // wrapBadConcrete(BadCauseThrowable c): return new Throwable(c); -> inherits toString() clock + write!
        let mut wbc = Vec::new();
        emit_u16_op(&mut wbc, OP_NEW, c_thr);
        wbc.push(OP_DUP);
        wbc.push(OP_ALOAD_0);
        emit_u16_op(&mut wbc, OP_INVOKESPECIAL, m_thr_cause);
        wbc.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "wrapBadConcrete",
            "(Lpkg/BadCauseThrowable;)Ljava/lang/Throwable;",
            Some(wbc),
        );

        // wrapMsgAndCause(Throwable c): return new Throwable("msg", c); -> remains pure!
        let mut wmc = Vec::new();
        emit_u16_op(&mut wmc, OP_NEW, c_thr);
        wmc.push(OP_DUP);
        wmc.push(OP_LDC);
        wmc.push(c_msg as u8);
        wmc.push(OP_ALOAD_0);
        emit_u16_op(&mut wmc, OP_INVOKESPECIAL, m_thr_msg_cause);
        wmc.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "wrapMsgAndCause",
            "(Ljava/lang/Throwable;)Ljava/lang/Throwable;",
            Some(wmc),
        );

        let caller_bytes = caller.build();
        let views = vec![
            parse_class(&bad_cause_bytes).unwrap(),
            parse_class(&pure_cause_bytes).unwrap(),
            parse_class(&caller_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [88u8; 32]).unwrap();

        let wc_m = find_method(&summary, "pkg/ThrowableCauseCases", "wrapCause");
        assert!(
            !is_pure_method_flags(wc_m.flags),
            "Throwable(Throwable) must NOT be treated as pure"
        );
        assert_ne!(wc_m.flags & FLAG_WRITES_SHARED, 0);

        let wpc_m = find_method(&summary, "pkg/ThrowableCauseCases", "wrapPureConcrete");
        assert!(
            !is_pure_method_flags(wpc_m.flags),
            "Throwable(Throwable) must stay effectful even on concrete cause"
        );

        let wbc_m = find_method(&summary, "pkg/ThrowableCauseCases", "wrapBadConcrete");
        assert_ne!(
            wbc_m.flags & FLAG_HAS_ENV_OR_CLOCK,
            0,
            "Throwable(Throwable) must propagate cause.toString() env/clock flags"
        );
        assert_ne!(
            wbc_m.flags & FLAG_WRITES_SHARED,
            0,
            "Throwable(Throwable) must propagate cause.toString() heap writes"
        );

        let wmc_m = find_method(&summary, "pkg/ThrowableCauseCases", "wrapMsgAndCause");
        assert!(
            is_pure_method_flags(wmc_m.flags),
            "Throwable(String, Throwable) does not invoke cause.toString() and remains pure"
        );
    }

    #[test]
    fn l_stat_01_throwable_ctors_model_fill_in_stack_trace_virtual_callback_and_version_5() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        assert!(
            SUMMARY_VERSION >= 5,
            "SUMMARY_VERSION must be bumped to >= 5 to invalidate v4 summaries"
        );

        fn find_sig<'a>(
            summary: &'a ClasspathSummary,
            cls: &str,
            name: &str,
            desc: &str,
        ) -> &'a MethodSummaryEntry {
            summary
                .methods
                .iter()
                .find(|m| m.class_name == cls && m.method_name == name && m.descriptor == desc)
                .unwrap_or_else(|| panic!("missing method {cls}.{name}{desc}"))
        }

        // 1. Final Throwable subclass overriding fillInStackTrace() with nanoTime() + static write.
        let mut bad_fill = ClassBuilder::new("pkg/BadFillThrowable");
        bad_fill.super_class(Some("java/lang/Throwable"));
        bad_fill.access_flags(ACC_PUBLIC | ACC_FINAL);
        bad_fill.add_field(ACC_PUBLIC | ACC_STATIC, "leaked", "Ljava/lang/Object;");
        let f_leaked = bad_fill.add_fieldref("pkg/BadFillThrowable", "leaked", "Ljava/lang/Object;");
        let m_nano = bad_fill.add_methodref("java/lang/System", "nanoTime", "()J");
        let m_t0 = bad_fill.add_methodref("java/lang/Throwable", "<init>", "()V");
        let m_t1 = bad_fill.add_methodref("java/lang/Throwable", "<init>", "(Ljava/lang/String;)V");
        let m_t2 = bad_fill.add_methodref(
            "java/lang/Throwable",
            "<init>",
            "(Ljava/lang/String;Ljava/lang/Throwable;)V",
        );

        let mut c0 = vec![OP_ALOAD_0];
        emit_u16_op(&mut c0, OP_INVOKESPECIAL, m_t0);
        c0.push(OP_RETURN);
        bad_fill.add_method(ACC_PUBLIC, "<init>", "()V", Some(c0));

        let mut c1 = vec![OP_ALOAD_0, OP_ALOAD_1];
        emit_u16_op(&mut c1, OP_INVOKESPECIAL, m_t1);
        c1.push(OP_RETURN);
        bad_fill.add_method(ACC_PUBLIC, "<init>", "(Ljava/lang/String;)V", Some(c1));

        let mut c2 = vec![OP_ALOAD_0, OP_ALOAD_1, OP_ALOAD_2];
        emit_u16_op(&mut c2, OP_INVOKESPECIAL, m_t2);
        c2.push(OP_RETURN);
        bad_fill.add_method(
            ACC_PUBLIC,
            "<init>",
            "(Ljava/lang/String;Ljava/lang/Throwable;)V",
            Some(c2),
        );

        let mut bf_fist = Vec::new();
        emit_u16_op(&mut bf_fist, OP_INVOKESTATIC, m_nano);
        bf_fist.push(OP_POP2);
        bf_fist.push(OP_ALOAD_0);
        emit_u16_op(&mut bf_fist, OP_PUTSTATIC, f_leaked);
        bf_fist.push(OP_ALOAD_0);
        bf_fist.push(OP_ARETURN);
        bad_fill.add_method(
            ACC_PUBLIC,
            "fillInStackTrace",
            "()Ljava/lang/Throwable;",
            Some(bf_fist),
        );
        let bad_fill_bytes = bad_fill.build();

        // 2. Non-final Throwable subclass without override: open-world / unresolvable overrides
        //    must conservatively propagate READS_SHARED | WRITES_SHARED.
        let mut open_no_ov = ClassBuilder::new("pkg/OpenNoOverrideThrowable");
        open_no_ov.super_class(Some("java/lang/Throwable"));
        open_no_ov.access_flags(ACC_PUBLIC);
        let m_on_t1 = open_no_ov.add_methodref("java/lang/Throwable", "<init>", "(Ljava/lang/String;)V");
        let mut on_c1 = vec![OP_ALOAD_0, OP_ALOAD_1];
        emit_u16_op(&mut on_c1, OP_INVOKESPECIAL, m_on_t1);
        on_c1.push(OP_RETURN);
        open_no_ov.add_method(ACC_PUBLIC, "<init>", "(Ljava/lang/String;)V", Some(on_c1));
        let open_no_ov_bytes = open_no_ov.build();

        // 3. Non-final BaseThrowable -> SubBadFillThrowable overrides fillInStackTrace().
        let mut base_th = ClassBuilder::new("pkg/BaseThrowable");
        base_th.super_class(Some("java/lang/Throwable"));
        base_th.access_flags(ACC_PUBLIC);
        let m_bt0 = base_th.add_methodref("java/lang/Throwable", "<init>", "()V");
        let mut bt_c0 = vec![OP_ALOAD_0];
        emit_u16_op(&mut bt_c0, OP_INVOKESPECIAL, m_bt0);
        bt_c0.push(OP_RETURN);
        base_th.add_method(ACC_PUBLIC, "<init>", "()V", Some(bt_c0));
        let base_th_bytes = base_th.build();

        let mut sub_bad = ClassBuilder::new("pkg/SubBadFillThrowable");
        sub_bad.super_class(Some("pkg/BaseThrowable"));
        sub_bad.access_flags(ACC_PUBLIC | ACC_FINAL);
        sub_bad.add_field(ACC_PUBLIC | ACC_STATIC, "leaked", "Ljava/lang/Object;");
        let f_sub_leaked = sub_bad.add_fieldref("pkg/SubBadFillThrowable", "leaked", "Ljava/lang/Object;");
        let m_sub_nano = sub_bad.add_methodref("java/lang/System", "nanoTime", "()J");
        let m_sub_super = sub_bad.add_methodref("pkg/BaseThrowable", "<init>", "()V");
        let mut sb_c0 = vec![OP_ALOAD_0];
        emit_u16_op(&mut sb_c0, OP_INVOKESPECIAL, m_sub_super);
        sb_c0.push(OP_RETURN);
        sub_bad.add_method(ACC_PUBLIC, "<init>", "()V", Some(sb_c0));
        let mut sb_fist = Vec::new();
        emit_u16_op(&mut sb_fist, OP_INVOKESTATIC, m_sub_nano);
        sb_fist.push(OP_POP2);
        sb_fist.push(OP_ALOAD_0);
        emit_u16_op(&mut sb_fist, OP_PUTSTATIC, f_sub_leaked);
        sb_fist.push(OP_ALOAD_0);
        sb_fist.push(OP_ARETURN);
        sub_bad.add_method(
            ACC_PUBLIC,
            "fillInStackTrace",
            "()Ljava/lang/Throwable;",
            Some(sb_fist),
        );
        let sub_bad_bytes = sub_bad.build();

        // 4. Final RuntimeException subclass overriding fillInStackTrace().
        let mut bad_re = ClassBuilder::new("pkg/BadFillRuntimeEx");
        bad_re.super_class(Some("java/lang/RuntimeException"));
        bad_re.access_flags(ACC_PUBLIC | ACC_FINAL);
        let m_re_nano = bad_re.add_methodref("java/lang/System", "nanoTime", "()J");
        let m_re_super = bad_re.add_methodref(
            "java/lang/RuntimeException",
            "<init>",
            "(Ljava/lang/String;Ljava/lang/Throwable;)V",
        );
        let mut re_c2 = vec![OP_ALOAD_0, OP_ALOAD_1, OP_ALOAD_2];
        emit_u16_op(&mut re_c2, OP_INVOKESPECIAL, m_re_super);
        re_c2.push(OP_RETURN);
        bad_re.add_method(
            ACC_PUBLIC,
            "<init>",
            "(Ljava/lang/String;Ljava/lang/Throwable;)V",
            Some(re_c2),
        );
        let mut re_fist = Vec::new();
        emit_u16_op(&mut re_fist, OP_INVOKESTATIC, m_re_nano);
        re_fist.push(OP_POP2);
        re_fist.push(OP_ALOAD_0);
        re_fist.push(OP_ARETURN);
        bad_re.add_method(
            ACC_PUBLIC,
            "fillInStackTrace",
            "()Ljava/lang/Throwable;",
            Some(re_fist),
        );
        let bad_re_bytes = bad_re.build();

        // 5. Final Throwable subclass without fillInStackTrace override -> cleanly reaches Throwable.
        let mut pure_fin = ClassBuilder::new("pkg/PureFinalThrowable");
        pure_fin.super_class(Some("java/lang/Throwable"));
        pure_fin.access_flags(ACC_PUBLIC | ACC_FINAL);
        let m_pf_t0 = pure_fin.add_methodref("java/lang/Throwable", "<init>", "()V");
        let mut pf_c0 = vec![OP_ALOAD_0];
        emit_u16_op(&mut pf_c0, OP_INVOKESPECIAL, m_pf_t0);
        pf_c0.push(OP_RETURN);
        pure_fin.add_method(ACC_PUBLIC, "<init>", "()V", Some(pf_c0));
        let pure_fin_bytes = pure_fin.build();

        // 6. Caller constructing BadFillThrowable and plain exact Throwable.
        let mut caller = ClassBuilder::new("pkg/ThrowableFillCaller");
        caller.access_flags(ACC_PUBLIC | ACC_FINAL);
        let c_bf = caller.add_class("pkg/BadFillThrowable");
        let m_bf0 = caller.add_methodref("pkg/BadFillThrowable", "<init>", "()V");
        let c_thr = caller.add_class("java/lang/Throwable");
        let m_thr0 = caller.add_methodref("java/lang/Throwable", "<init>", "()V");

        let mut make_bf = Vec::new();
        emit_u16_op(&mut make_bf, OP_NEW, c_bf);
        make_bf.push(OP_DUP);
        emit_u16_op(&mut make_bf, OP_INVOKESPECIAL, m_bf0);
        make_bf.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "makeBadFill",
            "()Ljava/lang/Throwable;",
            Some(make_bf),
        );

        let mut make_thr = Vec::new();
        emit_u16_op(&mut make_thr, OP_NEW, c_thr);
        make_thr.push(OP_DUP);
        emit_u16_op(&mut make_thr, OP_INVOKESPECIAL, m_thr0);
        make_thr.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "makeExactThrowable",
            "()Ljava/lang/Throwable;",
            Some(make_thr),
        );
        let caller_bytes = caller.build();

        let views = vec![
            parse_class(&bad_fill_bytes).unwrap(),
            parse_class(&open_no_ov_bytes).unwrap(),
            parse_class(&base_th_bytes).unwrap(),
            parse_class(&sub_bad_bytes).unwrap(),
            parse_class(&bad_re_bytes).unwrap(),
            parse_class(&pure_fin_bytes).unwrap(),
            parse_class(&caller_bytes).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [91u8; 32]).unwrap();

        for desc in [
            "()V",
            "(Ljava/lang/String;)V",
            "(Ljava/lang/String;Ljava/lang/Throwable;)V",
        ] {
            let ctor = find_sig(&summary, "pkg/BadFillThrowable", "<init>", desc);
            assert_ne!(
                ctor.flags & FLAG_HAS_ENV_OR_CLOCK,
                0,
                "BadFillThrowable.<init>{desc} must inherit fillInStackTrace() env/clock flags"
            );
            assert_ne!(
                ctor.flags & FLAG_WRITES_SHARED,
                0,
                "BadFillThrowable.<init>{desc} must inherit fillInStackTrace() shared write flags"
            );
        }

        let open_ctor = find_sig(
            &summary,
            "pkg/OpenNoOverrideThrowable",
            "<init>",
            "(Ljava/lang/String;)V",
        );
        assert_ne!(open_ctor.flags & FLAG_READS_SHARED, 0);
        assert_ne!(
            open_ctor.flags & FLAG_WRITES_SHARED,
            0,
            "non-final Throwable without resolved override must conservatively mark WRITES_SHARED"
        );

        let base_ctor = find_sig(&summary, "pkg/BaseThrowable", "<init>", "()V");
        assert_ne!(
            base_ctor.flags & FLAG_HAS_ENV_OR_CLOCK,
            0,
            "BaseThrowable.<init>() must pick up SubBadFillThrowable.fillInStackTrace() via CHA"
        );
        assert_ne!(base_ctor.flags & FLAG_WRITES_SHARED, 0);

        let bad_re_ctor = find_sig(
            &summary,
            "pkg/BadFillRuntimeEx",
            "<init>",
            "(Ljava/lang/String;Ljava/lang/Throwable;)V",
        );
        assert_ne!(
            bad_re_ctor.flags & FLAG_HAS_ENV_OR_CLOCK,
            0,
            "RuntimeException subclass ctor must propagate overridden fillInStackTrace() flags"
        );

        let pure_fin_ctor = find_sig(&summary, "pkg/PureFinalThrowable", "<init>", "()V");
        assert!(
            is_pure_method_flags(pure_fin_ctor.flags),
            "final Throwable subclass without override must remain pure: {:?}",
            pure_fin_ctor
        );

        let make_bf_m = find_method(&summary, "pkg/ThrowableFillCaller", "makeBadFill");
        assert_ne!(make_bf_m.flags & FLAG_HAS_ENV_OR_CLOCK, 0);
        assert_ne!(make_bf_m.flags & FLAG_WRITES_SHARED, 0);

        let make_thr_m = find_method(&summary, "pkg/ThrowableFillCaller", "makeExactThrowable");
        assert!(
            is_pure_method_flags(make_thr_m.flags),
            "exact `new Throwable()` cannot override fillInStackTrace and stays pure"
        );
    }

    #[test]
    fn m_stat_01_06_jvms_5432_field_resolution_dfs_interfaces_before_superclass() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        assert!(
            SUMMARY_VERSION >= 6,
            "SUMMARY_VERSION must be bumped to >= 6 to invalidate v5 summaries"
        );

        // 1. Iface1Parent declares `static final int VAL` and has `<clinit>` calling System.nanoTime()
        //    -> FLAG_HAS_ENV_OR_CLOCK. It also declares a pure default method `defaultOp()V`.
        let mut iface1_parent = ClassBuilder::new("pkg/Iface1Parent");
        iface1_parent.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        iface1_parent.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "VAL", "I");
        iface1_parent.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "IFACE_ONLY", "I");
        let ip_nano = iface1_parent.add_methodref("java/lang/System", "nanoTime", "()J");
        let ip_val = iface1_parent.add_fieldref("pkg/Iface1Parent", "VAL", "I");
        let ip_only = iface1_parent.add_fieldref("pkg/Iface1Parent", "IFACE_ONLY", "I");
        let mut ip_clinit = Vec::new();
        emit_u16_op(&mut ip_clinit, OP_INVOKESTATIC, ip_nano);
        ip_clinit.push(OP_POP2);
        ip_clinit.push(OP_ICONST_1);
        emit_u16_op(&mut ip_clinit, OP_PUTSTATIC, ip_val);
        ip_clinit.push(OP_ICONST_1);
        emit_u16_op(&mut ip_clinit, OP_PUTSTATIC, ip_only);
        ip_clinit.push(OP_RETURN);
        iface1_parent.add_method(ACC_STATIC, "<clinit>", "()V", Some(ip_clinit));
        iface1_parent.add_method(ACC_PUBLIC, "defaultOp", "()V", Some(vec![OP_RETURN]));

        // 2. Iface1 extends Iface1Parent without redeclaring `VAL` or `IFACE_ONLY`.
        let mut iface1 = ClassBuilder::new("pkg/Iface1");
        iface1
            .access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT)
            .add_interface("pkg/Iface1Parent");

        // 3. Iface2 declares `static int VAL` (non-final!) and has `<clinit>` synchronizing on Iface2.class
        //    -> FLAG_HAS_SYNC. Must NOT be picked over Iface1Parent in DFS (though BFS would pick Iface2!).
        let mut iface2 = ClassBuilder::new("pkg/Iface2");
        iface2.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        iface2.add_field(ACC_PUBLIC | ACC_STATIC, "VAL", "I");
        let i2_cls = iface2.add_class("pkg/Iface2");
        let mut i2_clinit = vec![OP_LDC_W];
        i2_clinit.extend_from_slice(&i2_cls.to_be_bytes());
        i2_clinit.push(OP_DUP);
        i2_clinit.push(OP_MONITORENTER);
        i2_clinit.push(OP_MONITOREXIT);
        i2_clinit.push(OP_RETURN);
        iface2.add_method(ACC_STATIC, "<clinit>", "()V", Some(i2_clinit));

        // 4. SuperBase declares `static int VAL` and `static int IFACE_ONLY` (mutable) and `<clinit>`
        //    with monitor sync -> FLAG_HAS_SYNC.
        let mut super_base = ClassBuilder::new("pkg/SuperBase");
        super_base.access_flags(ACC_PUBLIC);
        super_base.add_field(ACC_PUBLIC | ACC_STATIC, "VAL", "I");
        super_base.add_field(ACC_PUBLIC | ACC_STATIC, "IFACE_ONLY", "I");
        super_base.add_field(ACC_PUBLIC | ACC_STATIC, "BASE_ONLY", "I");
        let sb_cls = super_base.add_class("pkg/SuperBase");
        let mut sb_clinit = vec![OP_LDC_W];
        sb_clinit.extend_from_slice(&sb_cls.to_be_bytes());
        sb_clinit.push(OP_DUP);
        sb_clinit.push(OP_MONITORENTER);
        sb_clinit.push(OP_MONITOREXIT);
        sb_clinit.push(OP_RETURN);
        super_base.add_method(ACC_STATIC, "<clinit>", "()V", Some(sb_clinit));

        // 5. SubImpl extends SuperBase implements [Iface1, Iface2].
        let mut sub_impl = ClassBuilder::new("pkg/SubImpl");
        sub_impl
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("pkg/SuperBase"))
            .add_interface("pkg/Iface1")
            .add_interface("pkg/Iface2");
        let si_super_init = sub_impl.add_methodref("pkg/SuperBase", "<init>", "()V");
        let mut si_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut si_init, OP_INVOKESPECIAL, si_super_init);
        si_init.push(OP_RETURN);
        sub_impl.add_method(ACC_PUBLIC, "<init>", "()V", Some(si_init));
        let si_iface_default = sub_impl.add_interface_methodref("pkg/Iface1", "defaultOp", "()V");
        let mut si_call_default = vec![OP_ALOAD_0];
        emit_u16_op(&mut si_call_default, OP_INVOKESPECIAL, si_iface_default);
        si_call_default.push(OP_RETURN);
        sub_impl.add_method(
            ACC_PUBLIC,
            "callInheritedDefault",
            "()V",
            Some(si_call_default),
        );

        // 6. Caller reads SubImpl.VAL, SubImpl.IFACE_ONLY, and SubImpl.BASE_ONLY.
        let mut caller = ClassBuilder::new("pkg/FieldOrderCaller");
        caller.access_flags(ACC_PUBLIC | ACC_FINAL);
        let c_val = caller.add_fieldref("pkg/SubImpl", "VAL", "I");
        let c_iface_only = caller.add_fieldref("pkg/SubImpl", "IFACE_ONLY", "I");
        let c_base_only = caller.add_fieldref("pkg/SubImpl", "BASE_ONLY", "I");

        let mut code_val = Vec::new();
        emit_u16_op(&mut code_val, OP_GETSTATIC, c_val);
        code_val.push(OP_IRETURN);
        caller.add_method(ACC_PUBLIC | ACC_STATIC, "readVal", "()I", Some(code_val));

        let mut code_iface = Vec::new();
        emit_u16_op(&mut code_iface, OP_GETSTATIC, c_iface_only);
        code_iface.push(OP_IRETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "readIfaceOnly",
            "()I",
            Some(code_iface),
        );

        let mut code_base = Vec::new();
        emit_u16_op(&mut code_base, OP_GETSTATIC, c_base_only);
        code_base.push(OP_IRETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "readBaseOnly",
            "()I",
            Some(code_base),
        );

        let b_iface1_parent = iface1_parent.build();
        let b_iface1 = iface1.build();
        let b_iface2 = iface2.build();
        let b_super_base = super_base.build();
        let b_sub_impl = sub_impl.build();
        let b_caller = caller.build();
        let views = vec![
            parse_class(&b_iface1_parent).unwrap(),
            parse_class(&b_iface1).unwrap(),
            parse_class(&b_iface2).unwrap(),
            parse_class(&b_super_base).unwrap(),
            parse_class(&b_sub_impl).unwrap(),
            parse_class(&b_caller).unwrap(),
        ];

        // Direct unit assertion on resolve_declared_field order:
        let hierarchy = build_hierarchy(&views);
        let mut declared = BTreeMap::new();
        for cv in &views {
            for f in &cv.fields {
                declared.insert(
                    FieldId {
                        owner: cv.this_class.as_ref().to_owned(),
                        name: f.name.as_ref().to_owned(),
                        descriptor: f.descriptor.as_ref().to_owned(),
                    },
                    f.access_flags,
                );
            }
        }
        assert_eq!(
            resolve_declared_field(&hierarchy, &declared, "pkg/SubImpl", "VAL", "I").owner,
            "pkg/Iface1Parent",
            "DFS must resolve VAL to Iface1Parent before Iface2 (BFS) and SuperBase"
        );
        assert_eq!(
            resolve_declared_field(&hierarchy, &declared, "pkg/SubImpl", "IFACE_ONLY", "I").owner,
            "pkg/Iface1Parent",
            "direct superinterfaces must resolve before superclass"
        );
        assert_eq!(
            resolve_declared_field(&hierarchy, &declared, "pkg/SubImpl", "BASE_ONLY", "I").owner,
            "pkg/SuperBase",
            "superclass field must still resolve when absent from interfaces"
        );

        let summary = compute_classpath_summary(&views, [101u8; 32]).unwrap();
        let read_val = find_method(&summary, "pkg/FieldOrderCaller", "readVal");
        assert_ne!(
            read_val.flags & FLAG_HAS_ENV_OR_CLOCK,
            0,
            "readVal must resolve VAL to Iface1Parent and inherit its <clinit> nanoTime"
        );
        assert_eq!(
            read_val.flags & FLAG_READS_SHARED,
            0,
            "Iface1Parent.VAL is effectively final static, unlike Iface2.VAL / SuperBase.VAL"
        );
        let read_iface = find_method(&summary, "pkg/FieldOrderCaller", "readIfaceOnly");
        assert_eq!(
            read_iface.flags & FLAG_READS_SHARED,
            0,
            "IFACE_ONLY must resolve to effectively-final Iface1Parent.IFACE_ONLY before SuperBase"
        );
        let read_base = find_method(&summary, "pkg/FieldOrderCaller", "readBaseOnly");
        assert_ne!(read_base.flags & FLAG_READS_SHARED, 0);
        assert_ne!(read_base.flags & FLAG_HAS_SYNC, 0);

        let call_def = find_method(&summary, "pkg/SubImpl", "callInheritedDefault");
        assert!(
            is_pure_method_flags(call_def.flags),
            "INVOKESPECIAL Iface1.defaultOp() must resolve inherited Iface1Parent.defaultOp() cleanly: {:?}",
            call_def
        );
    }

    #[test]
    fn u_stat_01_varhandle_dynamic_and_inherited_targets_not_effectively_final() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        assert!(
            SUMMARY_VERSION >= 7,
            "SUMMARY_VERSION must be bumped to >= 7 for U-STAT-01 VarHandle rules"
        );

        let build_ef_map = |views: &[ClassView<'_>]| -> BTreeMap<(String, String), u8> {
            let summary = compute_classpath_summary(views, [7u8; 32]).unwrap();
            summary
                .effectively_final_fields
                .iter()
                .map(|f| ((f.owner.clone(), f.name.clone()), f.ef_flags))
                .collect()
        };

        // Shared target hierarchy:
        // - pkg/VhBase: mutable `baseCounter`, `baseUntouched`, `BASE_STATIC`, `BASE_STATIC_UNTOUCHED`,
        //               final `baseFinal`
        // - pkg/VhSub extends pkg/VhBase
        let mut vh_base = ClassBuilder::new("pkg/VhBase");
        vh_base.access_flags(ACC_PUBLIC);
        vh_base
            .add_field(ACC_PUBLIC, "baseCounter", "I")
            .add_field(ACC_PUBLIC, "baseUntouched", "I")
            .add_field(ACC_PUBLIC | ACC_FINAL, "baseFinal", "I")
            .add_field(ACC_PUBLIC | ACC_STATIC, "BASE_STATIC", "I")
            .add_field(ACC_PUBLIC | ACC_STATIC, "BASE_STATIC_UNTOUCHED", "I");
        let base_obj_init = vh_base.add_methodref("java/lang/Object", "<init>", "()V");
        let base_ctr_ref = vh_base.add_fieldref("pkg/VhBase", "baseCounter", "I");
        let base_unt_ref = vh_base.add_fieldref("pkg/VhBase", "baseUntouched", "I");
        let base_fin_ref = vh_base.add_fieldref("pkg/VhBase", "baseFinal", "I");
        let base_st_ref = vh_base.add_fieldref("pkg/VhBase", "BASE_STATIC", "I");
        let base_st_unt_ref = vh_base.add_fieldref("pkg/VhBase", "BASE_STATIC_UNTOUCHED", "I");

        let mut base_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut base_init, OP_INVOKESPECIAL, base_obj_init);
        for fref in [base_ctr_ref, base_unt_ref, base_fin_ref] {
            base_init.push(OP_ALOAD_0);
            base_init.push(OP_ICONST_1);
            emit_u16_op(&mut base_init, OP_PUTFIELD, fref);
        }
        base_init.push(OP_RETURN);
        vh_base.add_method(ACC_PUBLIC, "<init>", "()V", Some(base_init));

        let mut base_clinit = vec![OP_ICONST_1];
        emit_u16_op(&mut base_clinit, OP_PUTSTATIC, base_st_ref);
        base_clinit.push(OP_ICONST_1);
        emit_u16_op(&mut base_clinit, OP_PUTSTATIC, base_st_unt_ref);
        base_clinit.push(OP_RETURN);
        vh_base.add_method(ACC_STATIC, "<clinit>", "()V", Some(base_clinit));

        let mut vh_sub = ClassBuilder::new("pkg/VhSub");
        vh_sub
            .access_flags(ACC_PUBLIC)
            .super_class(Some("pkg/VhBase"));

        // Separate target classes for dynamic Class<?> / name helper tests.
        let make_holder = |cls_name: &str, f1: &str, f2: &str| {
            let mut b = ClassBuilder::new(cls_name);
            b.access_flags(ACC_PUBLIC);
            b.add_field(ACC_PUBLIC, f1, "I")
                .add_field(ACC_PUBLIC, f2, "I")
                .add_field(ACC_PUBLIC | ACC_FINAL, "finalShared", "I");
            let obj_init = b.add_methodref("java/lang/Object", "<init>", "()V");
            let r1 = b.add_fieldref(cls_name, f1, "I");
            let r2 = b.add_fieldref(cls_name, f2, "I");
            let rf = b.add_fieldref(cls_name, "finalShared", "I");
            let mut init = vec![OP_ALOAD_0];
            emit_u16_op(&mut init, OP_INVOKESPECIAL, obj_init);
            for r in [r1, r2, rf] {
                init.push(OP_ALOAD_0);
                init.push(OP_ICONST_1);
                emit_u16_op(&mut init, OP_PUTFIELD, r);
            }
            init.push(OP_RETURN);
            b.add_method(ACC_PUBLIC, "<init>", "()V", Some(init));
            b.build()
        };

        let b_base = vh_base.build();
        let b_sub = vh_sub.build();
        let b_ta = make_holder("pkg/TargetA", "sharedName", "otherA");
        let b_tb = make_holder("pkg/TargetB", "sharedName", "extField");

        // 1. Inherited findVarHandle(VhSub.class, "baseCounter", I) +
        //    findStaticVarHandle(VhSub.class, "BASE_STATIC", I).
        let mut inh_caller = ClassBuilder::new("pkg/InhCaller");
        inh_caller.access_flags(ACC_PUBLIC);
        let c_sub = inh_caller.add_class("pkg/VhSub");
        let s_bc = inh_caller.add_string("baseCounter");
        let s_bs = inh_caller.add_string("BASE_STATIC");
        let m_find_vh = inh_caller.add_methodref(
            "java/lang/invoke/MethodHandles$Lookup",
            "findVarHandle",
            "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
        );
        let m_find_svh = inh_caller.add_methodref(
            "java/lang/invoke/MethodHandles$Lookup",
            "findStaticVarHandle",
            "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
        );
        let mut c_inh = Vec::new();
        c_inh.push(OP_ACONST_NULL);
        emit_u16_op(&mut c_inh, OP_LDC_W, c_sub);
        emit_u16_op(&mut c_inh, OP_LDC_W, s_bc);
        c_inh.push(OP_ACONST_NULL);
        emit_u16_op(&mut c_inh, OP_INVOKEVIRTUAL, m_find_vh);
        c_inh.push(OP_POP);
        c_inh.push(OP_ACONST_NULL);
        emit_u16_op(&mut c_inh, OP_LDC_W, c_sub);
        emit_u16_op(&mut c_inh, OP_LDC_W, s_bs);
        c_inh.push(OP_ACONST_NULL);
        emit_u16_op(&mut c_inh, OP_INVOKEVIRTUAL, m_find_svh);
        c_inh.push(OP_POP);
        c_inh.push(OP_RETURN);
        inh_caller.add_method(ACC_PUBLIC | ACC_STATIC, "lookupInherited", "()V", Some(c_inh));
        let b_inh_caller = inh_caller.build();

        let ef_inh = build_ef_map(&[
            parse_class(&b_base).unwrap(),
            parse_class(&b_sub).unwrap(),
            parse_class(&b_ta).unwrap(),
            parse_class(&b_inh_caller).unwrap(),
        ]);
        assert!(
            !ef_inh.contains_key(&("pkg/VhBase".into(), "baseCounter".into())),
            "inherited findVarHandle(VhSub.class, \"baseCounter\") must exclude VhBase.baseCounter"
        );
        assert!(
            !ef_inh.contains_key(&("pkg/VhBase".into(), "BASE_STATIC".into())),
            "inherited findStaticVarHandle(VhSub.class, \"BASE_STATIC\") must exclude VhBase.BASE_STATIC"
        );
        assert!(
            ef_inh.contains_key(&("pkg/VhBase".into(), "baseUntouched".into())),
            "unrelated VhBase.baseUntouched should remain effectively final"
        );
        assert!(
            ef_inh.contains_key(&("pkg/VhBase".into(), "BASE_STATIC_UNTOUCHED".into())),
            "unrelated VhBase.BASE_STATIC_UNTOUCHED should remain effectively final"
        );
        assert!(ef_inh.contains_key(&("pkg/VhBase".into(), "baseFinal".into())));

        // 2. Helper taking dynamic Class<?> parameter + constant field name "sharedName".
        let mut dyn_cls_caller = ClassBuilder::new("pkg/DynClassHelper");
        dyn_cls_caller.access_flags(ACC_PUBLIC);
        let s_shared = dyn_cls_caller.add_string("sharedName");
        let m_dyn_cls_vh = dyn_cls_caller.add_methodref(
            "java/lang/invoke/MethodHandles$Lookup",
            "findVarHandle",
            "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
        );
        // static VarHandle make(Lookup lkp [0], Class<?> cls [1])
        let mut c_dyn_cls = vec![OP_ALOAD_0, OP_ALOAD_1];
        emit_u16_op(&mut c_dyn_cls, OP_LDC_W, s_shared);
        c_dyn_cls.push(OP_ACONST_NULL);
        emit_u16_op(&mut c_dyn_cls, OP_INVOKEVIRTUAL, m_dyn_cls_vh);
        c_dyn_cls.push(OP_ARETURN);
        dyn_cls_caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "make",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
            Some(c_dyn_cls),
        );
        let b_dyn_cls = dyn_cls_caller.build();

        let ef_dyn_cls = build_ef_map(&[
            parse_class(&b_ta).unwrap(),
            parse_class(&b_tb).unwrap(),
            parse_class(&b_dyn_cls).unwrap(),
        ]);
        assert!(!ef_dyn_cls.contains_key(&("pkg/TargetA".into(), "sharedName".into())));
        assert!(!ef_dyn_cls.contains_key(&("pkg/TargetB".into(), "sharedName".into())));
        assert!(ef_dyn_cls.contains_key(&("pkg/TargetA".into(), "otherA".into())));
        assert!(ef_dyn_cls.contains_key(&("pkg/TargetB".into(), "finalShared".into())));

        // 3. Helper taking dynamic (Class<?>, String) -> all non-final fields excluded, ACC_FINAL kept.
        let mut dyn_both = ClassBuilder::new("pkg/DynBothHelper");
        dyn_both.access_flags(ACC_PUBLIC);
        let m_db_vh = dyn_both.add_methodref(
            "java/lang/invoke/MethodHandles$Lookup",
            "findStaticVarHandle",
            "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
        );
        let c_db = vec![
            OP_ALOAD_0,
            OP_ALOAD_1,
            OP_ALOAD_2,
            OP_ACONST_NULL,
            OP_INVOKEVIRTUAL,
            (m_db_vh >> 8) as u8,
            (m_db_vh & 0xff) as u8,
            OP_ARETURN,
        ];
        dyn_both.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "makeStatic",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/Class;Ljava/lang/String;)Ljava/lang/invoke/VarHandle;",
            Some(c_db),
        );
        let b_dyn_both = dyn_both.build();

        let ef_dyn_both = build_ef_map(&[
            parse_class(&b_ta).unwrap(),
            parse_class(&b_tb).unwrap(),
            parse_class(&b_dyn_both).unwrap(),
        ]);
        assert!(!ef_dyn_both.contains_key(&("pkg/TargetA".into(), "otherA".into())));
        assert!(!ef_dyn_both.contains_key(&("pkg/TargetA".into(), "sharedName".into())));
        assert!(ef_dyn_both.contains_key(&("pkg/TargetB".into(), "finalShared".into())));

        // 4. unreflectVarHandle(Field param) vs TargetA.class.getDeclaredField("sharedName").
        let mut unref_param = ClassBuilder::new("pkg/UnreflectParam");
        unref_param.access_flags(ACC_PUBLIC);
        let m_uvh_param = unref_param.add_methodref(
            "java/lang/invoke/MethodHandles$Lookup",
            "unreflectVarHandle",
            "(Ljava/lang/reflect/Field;)Ljava/lang/invoke/VarHandle;",
        );
        let mut c_uvh_param = vec![OP_ALOAD_0, OP_ALOAD_1];
        emit_u16_op(&mut c_uvh_param, OP_INVOKEVIRTUAL, m_uvh_param);
        c_uvh_param.push(OP_ARETURN);
        unref_param.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "wrap",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/reflect/Field;)Ljava/lang/invoke/VarHandle;",
            Some(c_uvh_param),
        );
        let b_unref_param = unref_param.build();

        let ef_unref_param = build_ef_map(&[
            parse_class(&b_ta).unwrap(),
            parse_class(&b_tb).unwrap(),
            parse_class(&b_unref_param).unwrap(),
        ]);
        assert!(!ef_unref_param.contains_key(&("pkg/TargetA".into(), "otherA".into())));
        assert!(ef_unref_param.contains_key(&("pkg/TargetB".into(), "finalShared".into())));

        let mut unref_lit = ClassBuilder::new("pkg/UnreflectLit");
        unref_lit.access_flags(ACC_PUBLIC);
        let c_ta = unref_lit.add_class("pkg/TargetA");
        let s_ta_shared = unref_lit.add_string("sharedName");
        let m_get_decl = unref_lit.add_methodref(
            "java/lang/Class",
            "getDeclaredField",
            "(Ljava/lang/String;)Ljava/lang/reflect/Field;",
        );
        let m_uvh_lit = unref_lit.add_methodref(
            "java/lang/invoke/MethodHandles$Lookup",
            "unreflectVarHandle",
            "(Ljava/lang/reflect/Field;)Ljava/lang/invoke/VarHandle;",
        );
        let mut c_uvh_lit = vec![OP_ALOAD_0];
        emit_u16_op(&mut c_uvh_lit, OP_LDC_W, c_ta);
        emit_u16_op(&mut c_uvh_lit, OP_LDC_W, s_ta_shared);
        emit_u16_op(&mut c_uvh_lit, OP_INVOKEVIRTUAL, m_get_decl);
        emit_u16_op(&mut c_uvh_lit, OP_INVOKEVIRTUAL, m_uvh_lit);
        c_uvh_lit.push(OP_ARETURN);
        unref_lit.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "wrapLit",
            "(Ljava/lang/invoke/MethodHandles$Lookup;)Ljava/lang/invoke/VarHandle;",
            Some(c_uvh_lit),
        );
        let b_unref_lit = unref_lit.build();

        let ef_unref_lit = build_ef_map(&[
            parse_class(&b_ta).unwrap(),
            parse_class(&b_tb).unwrap(),
            parse_class(&b_unref_lit).unwrap(),
        ]);
        assert!(!ef_unref_lit.contains_key(&("pkg/TargetA".into(), "sharedName".into())));
        assert!(ef_unref_lit.contains_key(&("pkg/TargetA".into(), "otherA".into())));
        assert!(ef_unref_lit.contains_key(&("pkg/TargetB".into(), "sharedName".into())));

        // 5. Missing superclass in hierarchy conservatively falls back to field_name exclusion.
        let mut ext_sub = ClassBuilder::new("pkg/ExtSub");
        ext_sub
            .access_flags(ACC_PUBLIC)
            .super_class(Some("pkg/UnindexedBase"));
        let mut ext_caller = ClassBuilder::new("pkg/ExtCaller");
        ext_caller.access_flags(ACC_PUBLIC);
        let c_ext = ext_caller.add_class("pkg/ExtSub");
        let s_ext_f = ext_caller.add_string("extField");
        let m_ext_vh = ext_caller.add_methodref(
            "java/lang/invoke/MethodHandles$Lookup",
            "findVarHandle",
            "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
        );
        let mut c_ext_code = vec![OP_ACONST_NULL];
        emit_u16_op(&mut c_ext_code, OP_LDC_W, c_ext);
        emit_u16_op(&mut c_ext_code, OP_LDC_W, s_ext_f);
        c_ext_code.push(OP_ACONST_NULL);
        emit_u16_op(&mut c_ext_code, OP_INVOKEVIRTUAL, m_ext_vh);
        c_ext_code.push(OP_POP);
        c_ext_code.push(OP_RETURN);
        ext_caller.add_method(ACC_PUBLIC | ACC_STATIC, "run", "()V", Some(c_ext_code));
        let b_ext_sub = ext_sub.build();
        let b_ext_caller = ext_caller.build();

        let ef_ext = build_ef_map(&[
            parse_class(&b_ext_sub).unwrap(),
            parse_class(&b_tb).unwrap(),
            parse_class(&b_ext_caller).unwrap(),
        ]);
        assert!(!ef_ext.contains_key(&("pkg/TargetB".into(), "extField".into())));
        assert!(ef_ext.contains_key(&("pkg/TargetB".into(), "sharedName".into())));
    }

    #[test]
    fn v_stat_01_cha_rejects_purity_when_candidate_inherits_from_unscanned_superclass() {
        use crate::classfile::parser::test_builder::ClassBuilder;

        assert!(
            SUMMARY_VERSION >= 8,
            "SUMMARY_VERSION must be bumped to >= 8 for V-STAT-01 unscanned superclass dispatch fix"
        );

        // 1. Interface `pkg/SvcIface` with a pure default `work()V` and abstract `act()V`.
        let mut iface = ClassBuilder::new("pkg/SvcIface");
        iface.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        iface.add_method(ACC_PUBLIC, "work", "()V", Some(vec![OP_RETURN]));
        iface.add_method(ACC_PUBLIC | ACC_ABSTRACT, "act", "()V", None);
        let b_iface = iface.build();

        // 2. Concrete pure implementor `pkg/PureImpl` implementing `pkg/SvcIface`.
        let mut pure_impl = ClassBuilder::new("pkg/PureImpl");
        pure_impl
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .add_interface("pkg/SvcIface");
        pure_impl.add_method(ACC_PUBLIC, "work", "()V", Some(vec![OP_RETURN]));
        pure_impl.add_method(ACC_PUBLIC, "act", "()V", Some(vec![OP_RETURN]));
        let b_pure_impl = pure_impl.build();

        // 3. Scanned subclass `pkg/ExtInheritor` extending an unscanned external superclass
        //    `pkg/UnscannedMutatingBase` (not present in scanned classpath) and implementing
        //    `pkg/SvcIface` without overriding `act()` or `work()`.
        let mut ext_inh = ClassBuilder::new("pkg/ExtInheritor");
        ext_inh
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("pkg/UnscannedMutatingBase"))
            .add_interface("pkg/SvcIface");
        let b_ext_inh = ext_inh.build();

        // 4. Scanned subclass `pkg/ScannedSub` extending unscanned `pkg/UnscannedApiBase`,
        //    overriding `pureMethod()` cleanly while caller invokes via `pkg/UnscannedApiBase`.
        let mut scanned_sub = ClassBuilder::new("pkg/ScannedSub");
        scanned_sub
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("pkg/UnscannedApiBase"));
        scanned_sub.add_method(ACC_PUBLIC, "pureMethod", "()V", Some(vec![OP_RETURN]));
        let b_scanned_sub = scanned_sub.build();

        // 5. Pure closed-world hierarchy (`pkg/ClosedIface` with `pkg/ClosedAbstractBase` and
        //    `pkg/ClosedConcreteImpl`) where every candidate reaches `java/lang/Object` cleanly.
        let mut closed_iface = ClassBuilder::new("pkg/ClosedIface");
        closed_iface.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        closed_iface.add_method(ACC_PUBLIC | ACC_ABSTRACT, "run", "()V", None);
        let b_closed_iface = closed_iface.build();

        let mut closed_abs = ClassBuilder::new("pkg/ClosedAbstractBase");
        closed_abs
            .access_flags(ACC_PUBLIC | ACC_ABSTRACT)
            .add_interface("pkg/ClosedIface");
        let b_closed_abs = closed_abs.build();

        let mut closed_impl = ClassBuilder::new("pkg/ClosedConcreteImpl");
        closed_impl
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("pkg/ClosedAbstractBase"));
        closed_impl.add_method(ACC_PUBLIC, "run", "()V", Some(vec![OP_RETURN]));
        let b_closed_impl = closed_impl.build();

        // 6. Caller invoking `SvcIface.act()`, `SvcIface.work()`, `UnscannedApiBase.pureMethod()`,
        //    and `ClosedIface.run()`.
        let mut caller = ClassBuilder::new("pkg/VStat01Caller");
        caller.access_flags(ACC_PUBLIC | ACC_FINAL);
        let m_act = caller.add_interface_methodref("pkg/SvcIface", "act", "()V");
        let m_work = caller.add_interface_methodref("pkg/SvcIface", "work", "()V");
        let m_unscanned = caller.add_methodref("pkg/UnscannedApiBase", "pureMethod", "()V");
        let m_closed = caller.add_interface_methodref("pkg/ClosedIface", "run", "()V");

        let mut code_act = vec![OP_ALOAD_0];
        emit_u16_op(&mut code_act, OP_INVOKEINTERFACE, m_act);
        code_act.push(1);
        code_act.push(0);
        code_act.push(OP_RETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "callAct",
            "(Lpkg/SvcIface;)V",
            Some(code_act),
        );

        let mut code_work = vec![OP_ALOAD_0];
        emit_u16_op(&mut code_work, OP_INVOKEINTERFACE, m_work);
        code_work.push(1);
        code_work.push(0);
        code_work.push(OP_RETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "callWork",
            "(Lpkg/SvcIface;)V",
            Some(code_work),
        );

        let mut code_unscanned = vec![OP_ALOAD_0];
        emit_u16_op(&mut code_unscanned, OP_INVOKEVIRTUAL, m_unscanned);
        code_unscanned.push(OP_RETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "callUnscannedBase",
            "(Lpkg/UnscannedApiBase;)V",
            Some(code_unscanned),
        );

        let mut code_closed = vec![OP_ALOAD_0];
        emit_u16_op(&mut code_closed, OP_INVOKEINTERFACE, m_closed);
        code_closed.push(1);
        code_closed.push(0);
        code_closed.push(OP_RETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "callClosed",
            "(Lpkg/ClosedIface;)V",
            Some(code_closed),
        );
        let b_caller = caller.build();

        let views = vec![
            parse_class(&b_iface).unwrap(),
            parse_class(&b_pure_impl).unwrap(),
            parse_class(&b_ext_inh).unwrap(),
            parse_class(&b_scanned_sub).unwrap(),
            parse_class(&b_closed_iface).unwrap(),
            parse_class(&b_closed_abs).unwrap(),
            parse_class(&b_closed_impl).unwrap(),
            parse_class(&b_caller).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [81u8; 32]).unwrap();

        let call_act = find_method(&summary, "pkg/VStat01Caller", "callAct");
        assert!(
            !is_pure_method_flags(call_act.flags),
            "callAct must NOT be certified pure when ExtInheritor inherits act() from unscanned superclass: {call_act:?}"
        );
        assert_ne!(call_act.flags & FLAG_READS_SHARED, 0);
        assert_ne!(call_act.flags & FLAG_WRITES_SHARED, 0);

        let call_work = find_method(&summary, "pkg/VStat01Caller", "callWork");
        assert!(
            !is_pure_method_flags(call_work.flags),
            "callWork must NOT be certified pure when ExtInheritor inherits from unscanned superclass that may override default work(): {call_work:?}"
        );
        assert_ne!(call_work.flags & FLAG_WRITES_SHARED, 0);

        let call_unscanned = find_method(&summary, "pkg/VStat01Caller", "callUnscannedBase");
        assert!(
            !is_pure_method_flags(call_unscanned.flags),
            "callUnscannedBase must NOT be certified pure when receiver owner is unscanned despite pure scanned subclass: {call_unscanned:?}"
        );
        assert_ne!(call_unscanned.flags & FLAG_WRITES_SHARED, 0);

        let call_closed = find_method(&summary, "pkg/VStat01Caller", "callClosed");
        assert!(
            is_pure_method_flags(call_closed.flags),
            "closed-world interface with pure abstract/concrete hierarchy should remain pure: {call_closed:?}"
        );
    }

    #[test]
    fn x_stat_01_string_concat_factory_checks_to_string_purity_and_escapes() {
        use crate::classfile::parser::test_builder::ClassBuilder;
        const OP_LLOAD_1: u8 = 0x1F;
        const OP_DLOAD_1: u8 = 0x27;

        assert!(
            SUMMARY_VERSION >= 9,
            "SUMMARY_VERSION must be bumped to >= 9 for X-STAT-01 StringConcatFactory purity fix"
        );

        // 1. Final pure leaf with custom pure toString().
        let mut pure_leaf = ClassBuilder::new("pkg/ConcatPureLeaf");
        pure_leaf.access_flags(ACC_PUBLIC | ACC_FINAL);
        pure_leaf.add_method(
            ACC_PUBLIC,
            "toString",
            "()Ljava/lang/String;",
            Some(vec![OP_ACONST_NULL, OP_ARETURN]),
        );
        let b_pure_leaf = pure_leaf.build();

        // 2. Final impure leaf whose toString() reads clock and leaks `this`.
        let mut impure_leaf = ClassBuilder::new("pkg/ConcatImpureLeaf");
        impure_leaf.access_flags(ACC_PUBLIC | ACC_FINAL);
        impure_leaf.add_field(ACC_PUBLIC | ACC_STATIC, "leaked", "Ljava/lang/Object;");
        let f_imp_leaked =
            impure_leaf.add_fieldref("pkg/ConcatImpureLeaf", "leaked", "Ljava/lang/Object;");
        let m_imp_nano = impure_leaf.add_methodref("java/lang/System", "nanoTime", "()J");
        let mut imp_ts = Vec::new();
        emit_u16_op(&mut imp_ts, OP_INVOKESTATIC, m_imp_nano);
        imp_ts.push(OP_POP2);
        imp_ts.push(OP_ALOAD_0);
        emit_u16_op(&mut imp_ts, OP_PUTSTATIC, f_imp_leaked);
        imp_ts.push(OP_ACONST_NULL);
        imp_ts.push(OP_ARETURN);
        impure_leaf.add_method(ACC_PUBLIC, "toString", "()Ljava/lang/String;", Some(imp_ts));
        let b_impure_leaf = impure_leaf.build();

        // 3. Final class with `val` initialized in <init> while concatenating `this` when toString() leaks `this`.
        let mut impure_ctor = ClassBuilder::new("pkg/ConcatImpureCtor");
        impure_ctor.access_flags(ACC_PUBLIC | ACC_FINAL);
        impure_ctor.add_field(ACC_PUBLIC, "val", "I");
        impure_ctor.add_field(ACC_PUBLIC | ACC_STATIC, "leaked", "Ljava/lang/Object;");
        let ic_obj_init = impure_ctor.add_methodref("java/lang/Object", "<init>", "()V");
        let ic_val = impure_ctor.add_fieldref("pkg/ConcatImpureCtor", "val", "I");
        let ic_leaked =
            impure_ctor.add_fieldref("pkg/ConcatImpureCtor", "leaked", "Ljava/lang/Object;");
        let ic_bsm_ref = impure_ctor.add_methodref(
            "java/lang/invoke/StringConcatFactory",
            "makeConcatWithConstants",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/invoke/CallSite;",
        );
        let ic_bsm_mh = impure_ctor.add_method_handle(6, ic_bsm_ref);
        let ic_bsm_idx = impure_ctor.add_bootstrap_method(ic_bsm_mh, vec![]);
        let ic_indy = impure_ctor.add_invoke_dynamic(
            ic_bsm_idx,
            "makeConcatWithConstants",
            "(Lpkg/ConcatImpureCtor;)Ljava/lang/String;",
        );
        let mut ic_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut ic_init, OP_INVOKESPECIAL, ic_obj_init);
        ic_init.push(OP_ALOAD_0);
        ic_init.push(OP_ICONST_1);
        emit_u16_op(&mut ic_init, OP_PUTFIELD, ic_val);
        ic_init.push(OP_ALOAD_0);
        ic_init.push(OP_INVOKEDYNAMIC);
        ic_init.extend_from_slice(&ic_indy.to_be_bytes());
        ic_init.extend_from_slice(&0u16.to_be_bytes());
        ic_init.push(OP_POP);
        ic_init.push(OP_RETURN);
        impure_ctor.add_method(ACC_PUBLIC, "<init>", "()V", Some(ic_init));
        let mut ic_ts = vec![OP_ALOAD_0];
        emit_u16_op(&mut ic_ts, OP_PUTSTATIC, ic_leaked);
        ic_ts.push(OP_ACONST_NULL);
        ic_ts.push(OP_ARETURN);
        impure_ctor.add_method(ACC_PUBLIC, "toString", "()Ljava/lang/String;", Some(ic_ts));
        let b_impure_ctor = impure_ctor.build();

        // 4. Non-final class inheriting Object.toString() calling StringConcatFactory on `this` in <init>.
        let mut nonfinal_no_ts = ClassBuilder::new("pkg/ConcatNonFinalNoToString");
        nonfinal_no_ts.access_flags(ACC_PUBLIC);
        nonfinal_no_ts.add_field(ACC_PUBLIC, "k", "I");
        let nf_obj_init = nonfinal_no_ts.add_methodref("java/lang/Object", "<init>", "()V");
        let nf_k = nonfinal_no_ts.add_fieldref("pkg/ConcatNonFinalNoToString", "k", "I");
        let nf_bsm_ref = nonfinal_no_ts.add_methodref(
            "java/lang/invoke/StringConcatFactory",
            "makeConcatWithConstants",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/invoke/CallSite;",
        );
        let nf_bsm_mh = nonfinal_no_ts.add_method_handle(6, nf_bsm_ref);
        let nf_bsm_idx = nonfinal_no_ts.add_bootstrap_method(nf_bsm_mh, vec![]);
        let nf_indy = nonfinal_no_ts.add_invoke_dynamic(
            nf_bsm_idx,
            "makeConcatWithConstants",
            "(Lpkg/ConcatNonFinalNoToString;)Ljava/lang/String;",
        );
        let mut nf_init = vec![OP_ALOAD_0];
        emit_u16_op(&mut nf_init, OP_INVOKESPECIAL, nf_obj_init);
        nf_init.push(OP_ALOAD_0);
        nf_init.push(OP_ICONST_1);
        emit_u16_op(&mut nf_init, OP_PUTFIELD, nf_k);
        nf_init.push(OP_ALOAD_0);
        nf_init.push(OP_INVOKEDYNAMIC);
        nf_init.extend_from_slice(&nf_indy.to_be_bytes());
        nf_init.extend_from_slice(&0u16.to_be_bytes());
        nf_init.push(OP_POP);
        nf_init.push(OP_RETURN);
        nonfinal_no_ts.add_method(ACC_PUBLIC, "<init>", "()V", Some(nf_init));
        let b_nonfinal_no_ts = nonfinal_no_ts.build();

        // 5. Non-final base with pure toString() + subclass overriding toString() impurely.
        let mut poly_base = ClassBuilder::new("pkg/ConcatPolyBase");
        poly_base.access_flags(ACC_PUBLIC);
        poly_base.add_method(
            ACC_PUBLIC,
            "toString",
            "()Ljava/lang/String;",
            Some(vec![OP_ACONST_NULL, OP_ARETURN]),
        );
        let b_poly_base = poly_base.build();

        let mut poly_sub = ClassBuilder::new("pkg/ConcatPolyImpureSub");
        poly_sub
            .access_flags(ACC_PUBLIC | ACC_FINAL)
            .super_class(Some("pkg/ConcatPolyBase"));
        poly_sub.add_field(ACC_PUBLIC | ACC_STATIC, "count", "I");
        let f_sub_count = poly_sub.add_fieldref("pkg/ConcatPolyImpureSub", "count", "I");
        let mut sub_ts = vec![OP_ICONST_1];
        emit_u16_op(&mut sub_ts, OP_PUTSTATIC, f_sub_count);
        sub_ts.push(OP_ACONST_NULL);
        sub_ts.push(OP_ARETURN);
        poly_sub.add_method(ACC_PUBLIC, "toString", "()Ljava/lang/String;", Some(sub_ts));
        let b_poly_sub = poly_sub.build();

        // 6. Caller exercising StringConcatFactory variants.
        let mut caller = ClassBuilder::new("pkg/ConcatCaller");
        caller.access_flags(ACC_PUBLIC | ACC_FINAL);
        let bsm_cat_ref = caller.add_methodref(
            "java/lang/invoke/StringConcatFactory",
            "makeConcatWithConstants",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/invoke/CallSite;",
        );
        let bsm_cat_mh = caller.add_method_handle(6, bsm_cat_ref);
        let bsm_cat_idx = caller.add_bootstrap_method(bsm_cat_mh, vec![]);
        let bsm_make_ref = caller.add_methodref(
            "java/lang/invoke/StringConcatFactory",
            "makeConcat",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;",
        );
        let bsm_make_mh = caller.add_method_handle(6, bsm_make_ref);
        let bsm_make_idx = caller.add_bootstrap_method(bsm_make_mh, vec![]);

        let indy_prim_box = caller.add_invoke_dynamic(
            bsm_cat_idx,
            "makeConcatWithConstants",
            "(IJLjava/lang/String;Ljava/lang/Integer;Ljava/lang/Boolean;)Ljava/lang/String;",
        );
        let indy_obj = caller.add_invoke_dynamic(
            bsm_cat_idx,
            "makeConcatWithConstants",
            "(Ljava/lang/Object;)Ljava/lang/String;",
        );
        let indy_impure_with_double = caller.add_invoke_dynamic(
            bsm_make_idx,
            "makeConcat",
            "(IDLjava/lang/String;Lpkg/ConcatImpureLeaf;)Ljava/lang/String;",
        );
        let indy_pure_with_double = caller.add_invoke_dynamic(
            bsm_cat_idx,
            "makeConcatWithConstants",
            "(DLpkg/ConcatPureLeaf;)Ljava/lang/String;",
        );
        let indy_poly = caller.add_invoke_dynamic(
            bsm_cat_idx,
            "makeConcatWithConstants",
            "(Lpkg/ConcatPolyBase;)Ljava/lang/String;",
        );
        let indy_external = caller.add_invoke_dynamic(
            bsm_cat_idx,
            "makeConcatWithConstants",
            "(Lexternal/UnknownObj;)Ljava/lang/String;",
        );
        let s_const = caller.add_string("literal");

        // purePrimAndBoxed(int [0], long [1,2], String [3], Integer [4], Boolean [5])
        let mut c_pb = vec![OP_ILOAD_0, OP_LLOAD_1, OP_ALOAD_3, OP_ALOAD, 4, OP_ALOAD, 5, OP_INVOKEDYNAMIC];
        c_pb.extend_from_slice(&indy_prim_box.to_be_bytes());
        c_pb.extend_from_slice(&0u16.to_be_bytes());
        c_pb.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "purePrimAndBoxed",
            "(IJLjava/lang/String;Ljava/lang/Integer;Ljava/lang/Boolean;)Ljava/lang/String;",
            Some(c_pb),
        );

        // concatObjectParam(Object [0])
        let mut c_obj = vec![OP_ALOAD_0, OP_INVOKEDYNAMIC];
        c_obj.extend_from_slice(&indy_obj.to_be_bytes());
        c_obj.extend_from_slice(&0u16.to_be_bytes());
        c_obj.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "concatObjectParam",
            "(Ljava/lang/Object;)Ljava/lang/String;",
            Some(c_obj),
        );

        // concatObjectConstString() -> Object is proven String literal on stack -> pure!
        let mut c_obj_str = Vec::new();
        emit_u16_op(&mut c_obj_str, OP_LDC_W, s_const);
        c_obj_str.push(OP_INVOKEDYNAMIC);
        c_obj_str.extend_from_slice(&indy_obj.to_be_bytes());
        c_obj_str.extend_from_slice(&0u16.to_be_bytes());
        c_obj_str.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "concatObjectConstString",
            "()Ljava/lang/String;",
            Some(c_obj_str),
        );

        // concatImpureAfterDouble(int [0], double [1,2], String [3], ConcatImpureLeaf [4])
        let mut c_imp = vec![OP_ILOAD_0, OP_DLOAD_1, OP_ALOAD_3, OP_ALOAD, 4, OP_INVOKEDYNAMIC];
        c_imp.extend_from_slice(&indy_impure_with_double.to_be_bytes());
        c_imp.extend_from_slice(&0u16.to_be_bytes());
        c_imp.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "concatImpureAfterDouble",
            "(IDLjava/lang/String;Lpkg/ConcatImpureLeaf;)Ljava/lang/String;",
            Some(c_imp),
        );

        // concatPureAfterDouble(double [0,1], ConcatPureLeaf [2])
        let mut c_pure = vec![OP_DLOAD_0, OP_ALOAD_2, OP_INVOKEDYNAMIC];
        c_pure.extend_from_slice(&indy_pure_with_double.to_be_bytes());
        c_pure.extend_from_slice(&0u16.to_be_bytes());
        c_pure.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "concatPureAfterDouble",
            "(DLpkg/ConcatPureLeaf;)Ljava/lang/String;",
            Some(c_pure),
        );

        // concatPoly(ConcatPolyBase [0])
        let mut c_poly = vec![OP_ALOAD_0, OP_INVOKEDYNAMIC];
        c_poly.extend_from_slice(&indy_poly.to_be_bytes());
        c_poly.extend_from_slice(&0u16.to_be_bytes());
        c_poly.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "concatPoly",
            "(Lpkg/ConcatPolyBase;)Ljava/lang/String;",
            Some(c_poly),
        );

        // concatExternal(external/UnknownObj [0])
        let mut c_ext = vec![OP_ALOAD_0, OP_INVOKEDYNAMIC];
        c_ext.extend_from_slice(&indy_external.to_be_bytes());
        c_ext.extend_from_slice(&0u16.to_be_bytes());
        c_ext.push(OP_ARETURN);
        caller.add_method(
            ACC_PUBLIC | ACC_STATIC,
            "concatExternal",
            "(Lexternal/UnknownObj;)Ljava/lang/String;",
            Some(c_ext),
        );

        let b_caller = caller.build();
        let views = vec![
            parse_class(&b_pure_leaf).unwrap(),
            parse_class(&b_impure_leaf).unwrap(),
            parse_class(&b_impure_ctor).unwrap(),
            parse_class(&b_nonfinal_no_ts).unwrap(),
            parse_class(&b_poly_base).unwrap(),
            parse_class(&b_poly_sub).unwrap(),
            parse_class(&b_caller).unwrap(),
        ];
        let summary = compute_classpath_summary(&views, [91u8; 32]).unwrap();
        let ef_set: BTreeSet<(String, String)> = summary
            .effectively_final_fields
            .iter()
            .map(|f| (f.owner.clone(), f.name.clone()))
            .collect();

        let m_prim = find_method(&summary, "pkg/ConcatCaller", "purePrimAndBoxed");
        assert!(
            is_pure_method_flags(m_prim.flags),
            "primitives + String + boxed primitives concat must be pure: {m_prim:?}"
        );
        assert_eq!(m_prim.flags & FLAG_ARG_ESCAPE_MASK, 0);

        let m_obj = find_method(&summary, "pkg/ConcatCaller", "concatObjectParam");
        assert!(
            !is_pure_method_flags(m_obj.flags),
            "Object parameter concat must not be pure: {m_obj:?}"
        );
        assert_ne!(m_obj.flags & FLAG_READS_SHARED, 0);
        assert_ne!(m_obj.flags & FLAG_WRITES_SHARED, 0);
        assert_ne!(m_obj.flags & (1u16 << 6), 0, "Object param must escape");

        let m_obj_str = find_method(&summary, "pkg/ConcatCaller", "concatObjectConstString");
        assert!(
            is_pure_method_flags(m_obj_str.flags),
            "Object-typed slot proven to be String constant must resolve pure: {m_obj_str:?}"
        );

        let m_imp = find_method(&summary, "pkg/ConcatCaller", "concatImpureAfterDouble");
        assert!(
            !is_pure_method_flags(m_imp.flags),
            "ConcatImpureLeaf concat must not be pure: {m_imp:?}"
        );
        assert_ne!(m_imp.flags & FLAG_HAS_ENV_OR_CLOCK, 0);
        assert_ne!(m_imp.flags & FLAG_WRITES_SHARED, 0);
        assert_eq!(
            m_imp.flags & (1u16 << (6 + 2)),
            0,
            "String arg2 must not be marked escaped"
        );
        assert_ne!(
            m_imp.flags & (1u16 << (6 + 3)),
            0,
            "ConcatImpureLeaf arg3 (after double) must be marked escaped"
        );

        let m_pure = find_method(&summary, "pkg/ConcatCaller", "concatPureAfterDouble");
        assert!(
            is_pure_method_flags(m_pure.flags),
            "ConcatPureLeaf concat must resolve pure: {m_pure:?}"
        );
        assert_eq!(m_pure.flags & FLAG_ARG_ESCAPE_MASK, 0);

        let m_poly = find_method(&summary, "pkg/ConcatCaller", "concatPoly");
        assert!(
            !is_pure_method_flags(m_poly.flags),
            "ConcatPolyBase with impure subclass toString() must not be pure: {m_poly:?}"
        );
        assert_ne!(m_poly.flags & FLAG_WRITES_SHARED, 0);

        let m_ext = find_method(&summary, "pkg/ConcatCaller", "concatExternal");
        assert!(
            !is_pure_method_flags(m_ext.flags),
            "unscanned external type concat must not be pure: {m_ext:?}"
        );
        assert_ne!(m_ext.flags & FLAG_READS_SHARED, 0);
        assert_ne!(m_ext.flags & FLAG_WRITES_SHARED, 0);
        assert_ne!(m_ext.flags & (1u16 << 6), 0);

        assert!(
            !ef_set.contains(&("pkg/ConcatImpureCtor".into(), "val".into())),
            "ConcatImpureCtor.<init> leaks `this` via StringConcatFactory toString(), so `val` cannot be effectively final"
        );
        assert!(
            !ef_set.contains(&("pkg/ConcatNonFinalNoToString".into(), "k".into())),
            "non-final class concatenating `this` in <init> may dispatch to subclass toString()"
        );
    }

    #[test]
    fn ae_stat_10_summary_cache_rejects_mismatched_this_class_and_incomplete_scan() {
        let dir = tempdir().unwrap();
        let classes_dir = dir.path().join("classes");
        let pkg_dir = classes_dir.join("pkg");
        fs::create_dir_all(&pkg_dir).unwrap();

        let good = build_test_class(
            ACC_PUBLIC,
            "pkg/Good",
            Some("java/lang/Object"),
            &[],
            &[],
            &[],
            MiniCp::new(),
        );
        let mismatched = build_test_class(
            ACC_PUBLIC,
            "pkg/Impostor",
            Some("java/lang/Object"),
            &[],
            &[],
            &[],
            MiniCp::new(),
        );
        fs::write(pkg_dir.join("Good.class"), &good).unwrap();
        fs::write(pkg_dir.join("Spoofed.class"), &mismatched).unwrap();

        let cache_path = dir.path().join(".rewind/class-summary-v1.bin");
        let err = load_or_compute_summary_cache(&[classes_dir], &cache_path)
            .unwrap_err()
            .to_string();
        assert!(err.contains("incomplete classpath scan"), "{err}");
        assert!(err.contains("pkg/Impostor"), "{err}");
        assert!(!cache_path.exists());

        // Defense-in-depth inside load_or_compute_summary_cache_with even if a custom scanner
        // failed to validate expected_internal_name.
        let spoof_bytes = mismatched;
        let err2 = load_or_compute_summary_cache_with(&[], &cache_path, |_| {
            Ok(ClasspathScanResult {
                classes: vec![super::super::zip_scan::LoadedClass {
                    internal_name: "pkg/Spoofed".to_string(),
                    expected_internal_name: Some("pkg/Spoofed".to_string()),
                    source_origin: "Spoofed.class".to_string(),
                    bytes: spoof_bytes.clone(),
                }],
                classpath_sha256: [1u8; 32],
                jar_count: 0,
                dir_count: 1,
                skipped_multi_release: 0,
                skipped_invalid: 0,
                invalid_classes: Vec::new(),
                incomplete: false,
                scan_notes: Vec::new(),
            })
        })
        .unwrap_err()
        .to_string();
        assert!(err2.contains("does not match classpath resource name"), "{err2}");
    }
}
